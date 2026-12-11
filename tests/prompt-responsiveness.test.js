/* eslint-disable playwright/no-standalone-expect -- These parameterized Jest cases use test.each. */
import { afterEach, beforeEach, describe, expect, jest, test } from '@jest/globals';
import fs from 'node:fs';
import vm from 'node:vm';

const promptSource = fs.readFileSync(new URL('../public/scripts/PromptManager.js', import.meta.url), 'utf8');
const scriptSource = fs.readFileSync(new URL('../public/script.js', import.meta.url), 'utf8');
const openaiSource = fs.readFileSync(new URL('../public/scripts/openai.js', import.meta.url), 'utf8');

function extractFunction(source, name) {
    const match = source.match(new RegExp(`^(?:export )?(?:async )?function ${name}\\([^]*?^}$`, 'm'));
    if (!match) throw new Error(`Missing function ${name}`);
    return match[0].replace(/^export /, '');
}

function deferred() {
    let resolve, reject;
    const promise = new Promise((res, rej) => { resolve = res; reject = rej; });
    return { promise, resolve, reject };
}

async function flushMicrotasks() {
    for (let i = 0; i < 20; i++) await Promise.resolve();
}

function createPromptManager() {
    const context = vm.createContext({
        console: { warn: jest.fn() }, setTimeout, clearTimeout,
        debounce: fn => fn, debounce_timeout: { standard: 300, relaxed: 1000 },
        main_api: 'openai', is_send_press: false, is_group_generating: false,
        this_chid: '0', selected_group: null, getCurrentChatId: () => 'chat-a',
        document: { getElementById: () => null },
    });
    const source = promptSource.match(/^class PromptManager {[^]*?^}/m)[0];
    vm.runInContext(source + '\nthis.PromptManager = PromptManager;', context);
    const manager = new context.PromptManager();
    manager.activeCharacter = { id: 1 };
    manager.renderPromptManager = jest.fn(async () => {});
    manager.renderPromptManagerListItems = jest.fn(async () => {});
    manager.makeDraggable = jest.fn();
    manager.profileStart = jest.fn();
    manager.profileEnd = jest.fn();
    manager.tryGenerate = jest.fn(async () => {});
    return { context, manager };
}

describe('prompt manager background statistics', () => {
    beforeEach(() => jest.useFakeTimers());
    afterEach(() => { jest.clearAllTimers(); jest.useRealTimers(); });

    test('toggle state and icon update immediately while statistics are pending', async () => {
        const { context, manager } = createPromptManager();
        const pending = deferred();
        manager.tryGenerate.mockReturnValue(pending.promise);
        const entry = { enabled: true };
        const counts = { main: 10 };
        const icon = { classList: { toggle: jest.fn() } };
        const row = {
            dataset: { pmIdentifier: 'main' }, classList: { toggle: jest.fn() },
            querySelector: () => icon,
        };
        manager.getPromptOrderEntry = () => entry;
        manager.tokenHandler = { getCounts: () => counts };
        manager.saveServiceSettings = jest.fn();
        const assignment = promptSource.match(/ {8}this\.handleToggle = \(event\) => {[^]*?^ {8}};/m)[0];
        vm.runInContext('(function () {\n' + assignment + '\n})', context).call(manager);

        manager.handleToggle({ target: { closest: () => row } });
        expect(entry.enabled).toBe(false);
        expect(counts.main).toBeNull();
        expect(icon.classList.toggle).toHaveBeenCalledWith('fa-toggle-off', true);
        expect(manager.saveServiceSettings).toHaveBeenCalledTimes(1);
        expect(manager.tryGenerate).not.toHaveBeenCalled();
        await flushMicrotasks();
        expect(manager.renderPromptManagerListItems).toHaveBeenCalledTimes(1);
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(1);
        pending.resolve();
        await manager.waitForDryRun();
    });

    test('coalesces repeated requests and refreshes again for changes during a preview', async () => {
        const { manager } = createPromptManager();
        const first = deferred();
        manager.tryGenerate.mockReturnValueOnce(first.promise);
        manager.render();
        manager.render();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(1);
        manager.render();
        manager.render();
        expect(manager.isDryRunCurrent()).toBe(false);
        await jest.advanceTimersByTimeAsync(900);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(1);
        first.resolve();
        await manager.waitForDryRun();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(2);
        await manager.waitForDryRun();
    });

    test('live generation drops queued previews and can await an active preview', async () => {
        const { manager } = createPromptManager();
        manager.render();
        manager.pauseDryRun();
        await jest.advanceTimersByTimeAsync(600);
        expect(manager.tryGenerate).not.toHaveBeenCalled();
        manager.render(false);
        manager.resumeDryRun();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).not.toHaveBeenCalled();

        const pending = deferred();
        manager.tryGenerate.mockReturnValueOnce(pending.promise);
        manager.render();
        await jest.advanceTimersByTimeAsync(300);
        manager.pauseDryRun();
        let settled = false;
        const barrier = manager.waitForDryRun().then(() => { settled = true; });
        await flushMicrotasks();
        expect(settled).toBe(false);
        expect(manager.isDryRunCurrent()).toBe(false);
        pending.resolve();
        await barrier;
        expect(settled).toBe(true);
        manager.resumeDryRun();
    });

    test('resumes pending statistics when live generation stops before preparing context', async () => {
        const { manager } = createPromptManager();
        manager.render();
        manager.pauseDryRun();
        manager.resumeDryRun();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(1);
    });

    test('nested generations keep previews paused until both finish', async () => {
        const { manager } = createPromptManager();
        manager.pauseDryRun();
        manager.pauseDryRun();
        manager.render();
        manager.resumeDryRun();
        await jest.advanceTimersByTimeAsync(600);
        expect(manager.tryGenerate).not.toHaveBeenCalled();
        manager.resumeDryRun();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(1);
    });

    test.each(['chat', 'character', 'group'])('invalidates an active preview when the %s changes', async change => {
        const { context, manager } = createPromptManager();
        const pending = deferred();
        manager.tryGenerate.mockReturnValueOnce(pending.promise);
        manager.render();
        await jest.advanceTimersByTimeAsync(300);
        if (change === 'chat') context.getCurrentChatId = () => 'chat-b';
        if (change === 'character') context.this_chid = '1';
        if (change === 'group') context.selected_group = 'group-b';
        expect(manager.isDryRunCurrent()).toBe(false);
        const renders = manager.renderPromptManager.mock.calls.length;
        pending.resolve();
        await manager.waitForDryRun();
        expect(manager.renderPromptManager).toHaveBeenCalledTimes(renders);
    });

    test('live completion renders during sending and supersedes queued statistics', async () => {
        const { context, manager } = createPromptManager();
        context.is_send_press = true;
        manager.render();
        manager.error = 'Budget exceeded';
        manager.render(false);
        await flushMicrotasks();
        expect(manager.renderPromptManagerListItems).toHaveBeenCalledTimes(1);
        expect(manager.error).toBe('Budget exceeded');
        context.is_send_press = false;
        await jest.advanceTimersByTimeAsync(600);
        expect(manager.tryGenerate).not.toHaveBeenCalled();
    });

    test('a failed preview is caught and permits another refresh', async () => {
        const { context, manager } = createPromptManager();
        manager.tryGenerate.mockRejectedValueOnce(new Error('offline'));
        manager.render();
        await jest.advanceTimersByTimeAsync(300);
        await manager.waitForDryRun();
        expect(context.console.warn).toHaveBeenCalledTimes(1);
        manager.render();
        await jest.advanceTimersByTimeAsync(300);
        expect(manager.tryGenerate).toHaveBeenCalledTimes(2);
    });

    test('asynchronous template renders run serially and settle on the latest state', async () => {
        const { manager } = createPromptManager();
        const pending = deferred();
        manager.renderPromptManager.mockReturnValueOnce(pending.promise);
        manager.render(false);
        await flushMicrotasks();
        manager.render(false);
        manager.render(false);
        await flushMicrotasks();
        expect(manager.renderPromptManager).toHaveBeenCalledTimes(1);
        pending.resolve();
        await flushMicrotasks();
        expect(manager.renderPromptManager).toHaveBeenCalledTimes(2);
    });
});

describe('publishing prompt statistics', () => {
    test.each([false, true])('ignores outdated preview results with failure=%s', async failure => {
        const pending = deferred();
        let current = true;
        const manager = {
            activeCharacter: {}, serviceSettings: { openai_max_context: 1000, openai_max_tokens: 100 },
            isDryRunCurrent: () => current, setChatCompletion: jest.fn(),
            tokenHandler: { counts: {} }, render: jest.fn(),
        };
        const context = vm.createContext({
            promptManager: manager, power_user: {}, oai_settings: {},
            ChatCompletion: class {
                setTokenBudget() {}
                getChat() { return []; }
                log() {}
            },
            preparePromptsForChatCompletion: () => pending.promise,
            populateChatCompletion: jest.fn(async () => {}),
            eventSource: { emit: jest.fn(async () => {}) },
            event_types: { CHAT_COMPLETION_PROMPT_READY: 'ready' },
            toastr: { error: jest.fn() },
        });
        vm.runInContext(extractFunction(openaiSource, 'prepareOpenAIMessages'), context);
        const result = context.prepareOpenAIMessages({}, true);
        current = false;
        if (failure) pending.reject(new Error('obsolete failure'));
        else pending.resolve({});
        await result;
        expect(manager.setChatCompletion).not.toHaveBeenCalled();
        expect(context.toastr.error).not.toHaveBeenCalled();
    });
});

function createUserMessageContext() {
    const pending = deferred();
    const order = [];
    const text = jest.fn();
    let chatId = 'chat-a';
    const context = vm.createContext({
        console: { warn: jest.fn() },
        name1: 'User', user_avatar: 'user.png', this_chid: '0', selected_group: null,
        characters: [], chat: [], chat_metadata: {},
        power_user: { message_token_count_enabled: true, personas: {} },
        getRegexedString: value => value, regex_placement: { USER_INPUT: 1 },
        substituteParams: value => value, getMessageTimeStamp: () => '2026-12-10T10:00:00Z',
        removeMacros: value => value.replace(/\{\{.*?\}\}/g, ''),
        populateFileAttachment: async () => {}, statMesProcess: () => {},
        getTokenCountAsync: jest.fn(() => pending.promise),
        getCurrentChatId: () => chatId,
        saveChatConditional: jest.fn(async () => { order.push('save'); }),
        saveChatDebounced: jest.fn(),
        eventSource: { emit: jest.fn(async event => { order.push(event); }) },
        event_types: { MESSAGE_SENT: 'sent', USER_MESSAGE_RENDERED: 'rendered' },
        addOneMessage: jest.fn(() => { order.push('render'); }),
        reloadCurrentChat: jest.fn(async () => {}),
        chatElement: { find: jest.fn(() => ({ text })) },
    });
    vm.runInContext(['sendMessageAsUser', 'updateUserMessageTokenCount']
        .map(name => extractFunction(scriptSource, name)).join('\n'), context);
    return { context, pending, order, text, setChatId: value => { chatId = value; } };
}

describe('user message token decoration', () => {
    test('renders and returns before counting finishes, then updates and schedules persistence', async () => {
        const { context, pending, order, text } = createUserMessageContext();
        const message = await context.sendMessageAsUser('hello');
        expect(order).toEqual(['save', 'sent', 'render', 'rendered']);
        expect(message.extra.token_count).toBeUndefined();
        expect(context.getTokenCountAsync).toHaveBeenCalledWith('hello', 0);
        pending.resolve(12);
        await flushMicrotasks();
        expect(message.extra.token_count).toBe(12);
        expect(text).toHaveBeenCalledWith('12t');
        expect(context.saveChatDebounced).toHaveBeenCalledTimes(1);
    });

    test.each(['chat', 'character', 'group', 'delete', 'edit', 'disabled'])(
        'discards late display counts after %s changes', async change => {
            const { context, pending, text, setChatId } = createUserMessageContext();
            const message = await context.sendMessageAsUser('hello');
            if (change === 'chat') setChatId('chat-b');
            if (change === 'character') context.this_chid = '1';
            if (change === 'group') context.selected_group = 'group-b';
            if (change === 'delete') context.chat.length = 0;
            if (change === 'edit') message.mes = 'edited';
            if (change === 'disabled') context.power_user.message_token_count_enabled = false;
            pending.resolve(12);
            await flushMicrotasks();
            expect(message.extra.token_count).toBeUndefined();
            expect(text).not.toHaveBeenCalled();
            expect(context.saveChatDebounced).not.toHaveBeenCalled();
        },
    );

    test('finds the same message after its index changes', async () => {
        const { context, pending } = createUserMessageContext();
        await context.sendMessageAsUser('hello');
        context.chat.unshift({ mes: 'inserted earlier' });
        pending.resolve(12);
        await flushMicrotasks();
        expect(context.chatElement.find).toHaveBeenCalledWith('.mes[mesid="1"] .tokenCounterDisplay');
    });

    test('updates the reloaded message for insertion into chat history', async () => {
        const { context, pending, text } = createUserMessageContext();
        context.chat.push({ mes: 'existing message' });
        context.reloadCurrentChat.mockImplementation(async () => {
            context.chat.splice(0, context.chat.length, ...JSON.parse(JSON.stringify(context.chat)));
        });
        const original = await context.sendMessageAsUser('inserted', '', 0);
        expect(context.chat[0]).not.toBe(original);
        pending.resolve(12);
        await flushMicrotasks();
        expect(context.chat[0].extra.token_count).toBe(12);
        expect(text).toHaveBeenCalledWith('12t');
    });

    test('counting failures leave the sent message usable', async () => {
        const { context, pending } = createUserMessageContext();
        const message = await context.sendMessageAsUser('hello');
        pending.reject(new Error('offline'));
        await flushMicrotasks();
        expect(context.chat).toContain(message);
        expect(context.console.warn).toHaveBeenCalledTimes(1);
        expect(context.saveChatDebounced).not.toHaveBeenCalled();
    });

    test('respects disabled counters and retains the original bias counting input', async () => {
        const { context, pending } = createUserMessageContext();
        context.power_user.message_token_count_enabled = false;
        await context.sendMessageAsUser('uncounted');
        expect(context.getTokenCountAsync).not.toHaveBeenCalled();
        context.power_user.message_token_count_enabled = true;
        const message = await context.sendMessageAsUser('hello{{bias}}', 'bias');
        expect(message.mes).toBe('hello');
        expect(context.getTokenCountAsync).toHaveBeenCalledWith('hello{{bias}}', 0);
        pending.resolve(12);
        await flushMicrotasks();
    });
});
