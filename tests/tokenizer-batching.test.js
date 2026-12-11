/* eslint-disable playwright/no-standalone-expect -- These parameterized Jest cases use test.each. */
import { afterAll, beforeAll, describe, expect, jest, test } from '@jest/globals';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import vm from 'node:vm';
import express from 'express';
import { setConfigFilePath } from '../src/util.js';

const tokenizerSource = fs.readFileSync(new URL('../public/scripts/tokenizers.js', import.meta.url), 'utf8');
const openaiSource = fs.readFileSync(new URL('../public/scripts/openai.js', import.meta.url), 'utf8');
const worldInfoSource = fs.readFileSync(new URL('../public/scripts/world-info.js', import.meta.url), 'utf8');

function extractFunction(source, name) {
    const match = source.match(new RegExp(`^(?:export )?(?:async )?function ${name}\\([^]*?^}`, 'm'));
    if (!match) throw new Error(`Missing function ${name}`);
    return match[0].replace(/^export /, '');
}

function createTokenizerContext() {
    const requests = [];
    const cache = {};
    let model = 'gpt-4';
    const context = vm.createContext({
        getTokenizerModel: () => model,
        getTokenCacheObject: () => cache,
        getStringHash: value => value,
        main_api: 'openai', power_user: { token_padding: 64 },
        jQuery: { ajax: options => new Promise((resolve, reject) => requests.push({ options, resolve, reject })) },
    });
    vm.runInContext('const pendingOpenAITokenCounts = new Map();\n' +
        ['countTokensOpenAIAsync', 'countTokensOpenAIMessagesAsync', 'getTokenCountsAsync']
            .map(name => extractFunction(tokenizerSource, name)).join('\n'), context);
    return { context, requests, cache, setModel: value => { model = value; } };
}

describe('client tokenizer batches', () => {
    test('deduplicates concurrent messages, preserves order, and reuses cached counts', async () => {
        const { context, requests } = createTokenizerContext();
        const one = { role: 'user', content: 'one' };
        const two = { role: 'assistant', content: 'two' };
        const first = context.countTokensOpenAIMessagesAsync([one, two, one]);
        const concurrent = context.countTokensOpenAIAsync([two, one]);
        expect(requests).toHaveLength(1);
        expect(JSON.parse(requests[0].options.data)).toEqual([one, two]);
        requests[0].resolve({ token_counts: [11, 17] });
        expect(await first).toEqual([11, 17, 11]);
        expect(await concurrent).toBe(26);
        expect(await context.countTokensOpenAIAsync(one, true)).toBe(11);
        expect(requests).toHaveLength(1);
    });

    test.each(['network', 'length', 'invalid'])('cleans pending counts after a %s failure and permits retry', async failure => {
        const { context, requests, cache } = createTokenizerContext();
        const messages = [{ content: 'retry' }];
        const result = context.countTokensOpenAIMessagesAsync(messages);
        const rejected = result.catch(error => error);
        if (failure === 'network') requests[0].reject(new Error('offline'));
        else requests[0].resolve({ token_counts: failure === 'length' ? [] : ['NaN'] });
        expect(await rejected).toHaveProperty('message');
        expect(Object.keys(cache)).toHaveLength(0);
        const retry = context.countTokensOpenAIMessagesAsync(messages);
        expect(requests).toHaveLength(2);
        requests[1].resolve({ token_counts: [9] });
        expect(await retry).toEqual([9]);
    });

    test('keeps model keys and caller mutations isolated while counting', async () => {
        const { context, requests, cache, setModel } = createTokenizerContext();
        const message = { content: 'before' };
        const result = context.countTokensOpenAIMessagesAsync([message]);
        message.content = 'after';
        setModel('claude');
        const claudeResult = context.countTokensOpenAIAsync(message);
        requests[0].resolve({ token_counts: [12] });
        requests[1].resolve({ token_counts: [23] });
        expect(await result).toEqual([12]);
        expect(await claudeResult).toBe(23);
        expect(cache['gpt-4-' + JSON.stringify({ content: 'before' })]).toBe(12);
        expect(cache['gpt-4-' + JSON.stringify(message)]).toBeUndefined();
    });

    test('text batches retain empty text and raw-count semantics', async () => {
        const { context, requests } = createTokenizerContext();
        const result = context.getTokenCountsAsync(['', 'one', 'one', 'two']);
        expect(JSON.parse(requests[0].options.data)).toEqual([{ content: 'one' }, { content: 'two' }]);
        requests[0].resolve({ token_counts: [7, 13] });
        expect(await result).toEqual([0, 7, 7, 13]);
    });
});

function createMessageContext(model = 'gpt-4') {
    const rawCount = message => JSON.stringify(message).length + 3;
    const countBatch = jest.fn(async messages => messages.map(rawCount));
    const context = vm.createContext({
        console, getTokenizerModel: () => model,
        countTokensOpenAIMessagesAsync: countBatch,
        tokenHandler: { countAsync: async message => rawCount(message) - (model === 'claude' ? 0 : 2) },
        INJECTION_POSITION: { ABSOLUTE: 1 },
        promptManager: { isPromptDisabledForActiveCharacter: () => false, log: () => {} },
        ToolManager: { canPerformToolCalls: () => false },
        isImageInliningSupported: () => false,
        populationInjectionPrompts: async (_prompts, messages) => messages,
        populateChatHistory: async () => {}, populateDialogueExamples: async () => {},
        power_user: {}, oai_settings: {},
    });
    for (const name of ['TokenBudgetExceededError', 'Message', 'MessageCollection', 'ChatCompletion']) {
        const match = openaiSource.match(new RegExp(`^(?:export )?class ${name} [^]*?^}`, 'm'));
        vm.runInContext(match[0].replace(/^export /, '') + `\nthis.${name} = ${name};`, context);
    }
    vm.runInContext(extractFunction(openaiSource, 'populateChatCompletion'), context);
    return { context, countBatch };
}

describe('message counts and budgets', () => {
    test.each(['gpt-4', 'claude'])('batch and serial counts match for %s, including empty names', async model => {
        const { context } = createMessageContext(model);
        const entries = [
            { role: 'system', content: '中文', identifier: 'one', name: 'example' },
            { role: 'system', content: '', identifier: 'empty', name: '' },
            { role: 'system', content: 'text', identifier: 'unnamed' },
        ];
        const batched = await context.Message.createBatchAsync(entries);
        for (const [index, entry] of entries.entries()) {
            const serial = await context.Message.createAsync(entry.role, entry.content, entry.identifier);
            await serial.setName(entry.name);
            expect(batched[index].tokens).toBe(serial.tokens);
        }
    });

    test('deferred prompts debit the budget exactly once and reject overflow', async () => {
        const { context } = createMessageContext();
        const collection = [
            { identifier: 'main', role: 'system', content: 'main', system_prompt: true },
            { identifier: 'custom', role: 'user', content: 'custom', system_prompt: false },
        ];
        const prompts = {
            collection, overriddenPrompts: [],
            has: id => collection.some(prompt => prompt.identifier === id),
            get: id => collection.find(prompt => prompt.identifier === id) ?? { role: 'system', content: '', identifier: id },
            index: id => collection.findIndex(prompt => prompt.identifier === id),
        };
        const completion = new context.ChatCompletion();
        completion.setTokenBudget(500, 0);
        await context.populateChatCompletion(prompts, completion, { messages: [], messageExamples: [] });
        expect(completion.tokenBudget).toBe(500 - 3 - completion.getMessages().getTokens());
        const overflow = new context.ChatCompletion();
        overflow.setTokenBudget(4, 0);
        await expect(context.populateChatCompletion(prompts, overflow, { messages: [], messageExamples: [] })).rejects.toThrow('Token budged exceeded');
    });

    test('system-message squashing recounts each final group once', async () => {
        const { context, countBatch } = createMessageContext();
        const completion = new context.ChatCompletion();
        completion.setTokenBudget(500, 0);
        for (const [index, content] of ['a', 'b', 'c'].entries()) {
            const message = await context.Message.createAsync('system', content, String(index));
            completion.add(new context.MessageCollection(String(index), message));
        }
        await completion.squashSystemMessages();
        expect(completion.getMessages().collection).toHaveLength(1);
        expect(completion.getMessages().collection[0].content).toBe('a\nb\nc');
        expect(countBatch).toHaveBeenCalledTimes(1);
    });

    test('history budget exhaustion stops before preparing later side-effect macros', async () => {
        const { context } = createMessageContext();
        const preparePrompt = jest.fn(prompt => ({ ...prompt, content: prompt.content.includes('{{') ? 'x'.repeat(200) : prompt.content }));
        Object.assign(context, {
            selected_group: null,
            substituteParams: value => value,
            Prompt: class { constructor(prompt) { Object.assign(this, prompt); } },
            isVideoInliningSupported: () => false, isAudioInliningSupported: () => false,
            isReasoningSignatureSupported: () => false,
            interleaved_reasoning_providers: [], tool_reasoning_modes: { DISABLED: 0 },
            character_names_behavior: { COMPLETION: 1 },
        });
        context.ToolManager.isToolCallingSupported = () => false;
        context.promptManager.preparePrompt = preparePrompt;
        context.promptManager.serviceSettings = {};
        vm.runInContext(extractFunction(openaiSource, 'populateChatHistory'), context);
        const completion = new context.ChatCompletion();
        completion.setTokenBudget(100, 0);
        const messages = [
            { role: 'user', content: '{{setvar::must-not-run::1}}' },
            { role: 'assistant', content: '{{getvar::oversized}}' },
            { role: 'user', content: 'latest' },
        ];
        await context.populateChatHistory(messages, { has: id => id === 'chatHistory', index: () => 0 }, completion);
        expect(preparePrompt.mock.calls.map(([prompt]) => prompt.content)).toEqual(['latest', '{{getvar::oversized}}']);
        expect(completion.getMessages().getChat()).toHaveLength(0);
        expect(completion.getMessages().flatten().map(message => message.content)).toEqual(['latest']);
    });
});

describe('world info budget prefetch', () => {
    test('reuses exact cumulative counts and stops before macros or probability rolls', async () => {
        const count = text => text.length * 2 + (text.includes('a\nb') ? -3 : 0);
        const batch = jest.fn(async texts => texts.map(count));
        const context = vm.createContext({ getTokenCountsAsync: batch });
        vm.runInContext(extractFunction(worldInfoSource, 'getWorldInfoBudgetTokenCount'), context);
        const entries = [{ content: 'a' }, { content: 'b' }, { content: '{{setvar::x::1}}' }, { content: 'c' }];
        const cache = new Map();
        expect(await context.getWorldInfoBudgetTokenCount('a\n', entries, 0, cache)).toBe(count('a\n'));
        expect(await context.getWorldInfoBudgetTokenCount('a\nb\n', entries, 1, cache)).toBe(count('a\nb\n'));
        expect(batch).toHaveBeenCalledTimes(1);
        expect(batch.mock.calls[0][0]).toEqual(['a\n', 'a\nb\n']);
        entries[2] = { content: 'random', useProbability: true, probability: 50 };
        cache.clear();
        await context.getWorldInfoBudgetTokenCount('a\n', entries, 0, cache);
        expect(batch.mock.calls[1][0]).toEqual(['a\n', 'a\nb\n']);
        expect(await context.getWorldInfoBudgetTokenCount('changed\n', entries, 1, cache)).toBe(count('changed\n'));
    });

    test('bounds prefetch size for very large text', async () => {
        const batch = jest.fn(async texts => texts.map(text => text.length));
        const context = vm.createContext({ getTokenCountsAsync: batch });
        vm.runInContext(extractFunction(worldInfoSource, 'getWorldInfoBudgetTokenCount'), context);
        const large = 'x'.repeat(1024 * 1024);
        await context.getWorldInfoBudgetTokenCount(large, [{ content: large }, { content: 'b' }], 0, new Map());
        expect(batch.mock.calls[0][0]).toHaveLength(1);
    });
});

describe('tokenizer HTTP endpoints', () => {
    let server, baseUrl, directory, originalCwd;
    beforeAll(async () => {
        originalCwd = process.cwd();
        process.chdir(fs.realpathSync(new URL('..', import.meta.url)));
        directory = fs.mkdtempSync(path.join(os.tmpdir(), 'st-token-batch-'));
        const config = path.join(directory, 'config.yaml');
        fs.writeFileSync(config, 'enableDownloadableTokenizers: false\n');
        setConfigFilePath(config);
        const { router } = await import('../src/endpoints/tokenizers.js');
        const app = express();
        app.use(express.json());
        app.use(router);
        server = app.listen(0, '127.0.0.1');
        await new Promise(resolve => server.once('listening', resolve));
        baseUrl = `http://127.0.0.1:${server.address().port}`;
    });
    afterAll(async () => {
        if (server) await new Promise(resolve => server.close(resolve));
        fs.rmSync(directory, { recursive: true, force: true });
        process.chdir(originalCwd);
    });
    async function post(route, messages, model) {
        return fetch(`${baseUrl}/openai/${route}?model=${encodeURIComponent(model)}`, {
            method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(messages),
        });
    }
    test.each(['gpt-4', 'gpt-3.5-turbo-0301', 'gemini-4-carbon'])('batch matches independent count requests for %s', async model => {
        const messages = [{ role: 'system', content: '你好 Hello 👋' }, { role: 'user', content: '', name: '' }, { content: '超大文本\n'.repeat(1000) }];
        const batch = await (await post('count-batch', messages, model)).json();
        const serial = [];
        for (const message of messages) serial.push((await (await post('count', [message], model)).json()).token_count);
        expect(batch.token_counts).toEqual(serial);
    });
    test('accepts an empty batch and rejects non-array input', async () => {
        expect(await (await post('count-batch', [], 'gpt-4')).json()).toEqual({ token_counts: [] });
        expect((await post('count-batch', {}, 'gpt-4')).status).toBe(400);
    });
});
