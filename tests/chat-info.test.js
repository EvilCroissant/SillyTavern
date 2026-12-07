import { beforeAll, beforeEach, afterEach, describe, test, expect, jest } from '@jest/globals';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { execFileSync } from 'node:child_process';

// chats.js reads these config values at module load. Environment variables take
// precedence over config.yaml, so the module imports without a config file.
process.env.SILLYTAVERN_BACKUPS_CHAT_ENABLED = 'false';
process.env.SILLYTAVERN_BACKUPS_CHAT_MAXTOTALBACKUPS = '-1';
process.env.SILLYTAVERN_BACKUPS_CHAT_THROTTLEINTERVAL = '0';
process.env.SILLYTAVERN_BACKUPS_CHAT_CHECKINTEGRITY = 'true';

/** @type {import('../src/endpoints/chats.js')} */
let chats;

beforeAll(async () => {
    chats = await import('../src/endpoints/chats.js');
});

function makeChatJsonl() {
    return [
        JSON.stringify({ user_name: 'User', character_name: 'Char', chat_metadata: { note: 'meta' } }),
        JSON.stringify({ name: 'Char', is_user: false, mes: 'First message', send_date: '2026-01-01T00:00:00.000Z' }),
        JSON.stringify({ name: 'User', is_user: true, mes: 'Second message', send_date: '2026-01-02T00:00:00.000Z' }),
    ].join('\n');
}

describe('getChatInfo', () => {
    let tmpDir;
    let chatFile;

    beforeEach(() => {
        tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'st-chat-info-'));
        chatFile = path.join(tmpDir, 'chat.jsonl');
    });

    afterEach(() => {
        jest.restoreAllMocks();
        fs.rmSync(tmpDir, { recursive: true, force: true });
    });

    test('reads info from a normal chat file', async () => {
        fs.writeFileSync(chatFile, makeChatJsonl());
        const info = await chats.getChatInfo(chatFile, {}, true);
        expect(info.file_id).toBe('chat');
        expect(info.file_name).toBe('chat.jsonl');
        expect(info.chat_items).toBe(2);
        expect(info.mes).toBe('Second message');
        expect(info.last_mes).toBe('2026-01-02T00:00:00.000Z');
        expect(info.match).toBe(true);
        expect(info.chat_metadata).toEqual({ note: 'meta' });
    });

    test('returns defaults for an empty chat file', async () => {
        fs.writeFileSync(chatFile, '');
        const info = await chats.getChatInfo(chatFile);
        expect(info.file_name).toBe('chat.jsonl');
        expect(info.chat_items).toBe(0);
        expect(info.mes).toBe('[The chat is empty]');
        expect(info.match).toBe(false);
    });

    test('applies the matcher against message content', async () => {
        fs.writeFileSync(chatFile, makeChatJsonl());
        const matching = await chats.getChatInfo(chatFile, {}, false, line => line.includes('Second'));
        expect(matching.match).toBe(true);
        const nonMatching = await chats.getChatInfo(chatFile, {}, false, line => line.includes('nope'));
        expect(nonMatching.match).toBe(false);
    });

    test('evaluates each message once until a match is found', async () => {
        const lines = [JSON.stringify({ chat_metadata: {} })];
        for (let i = 0; i < 5_000; i++) {
            lines.push(JSON.stringify({ name: 'Char', mes: i === 4_999 ? 'needle' : `message ${i}` }));
        }
        fs.writeFileSync(chatFile, lines.join('\n'));

        const matcher = jest.fn(text => text.includes('needle'));
        const info = await chats.getChatInfo(chatFile, {}, false, matcher);

        expect(info.match).toBe(true);
        expect(matcher).toHaveBeenCalledTimes(5_000);
        expect(matcher).toHaveBeenLastCalledWith('needle');
    });

    test('resolves without match when the file was already deleted', async () => {
        const info = await chats.getChatInfo(path.join(tmpDir, 'gone.jsonl'));
        expect(info).toEqual({ match: false });
    });

    test('resolves without match when the file is deleted between stat and read', async () => {
        // Simulate the race: stat succeeds, but the file is gone when the stream opens
        jest.spyOn(fs.promises, 'stat').mockResolvedValue(/** @type {any} */({ size: 100, mtimeMs: 1_000_000 }));
        const info = await chats.getChatInfo(path.join(tmpDir, 'ghost.jsonl'));
        expect(info).toEqual({ match: false });
    });

    test('resolves instead of hanging when the file is truncated between stat and read', async () => {
        // Simulate the race: stat reports content, but the file is empty when read
        fs.writeFileSync(chatFile, '');
        jest.spyOn(fs.promises, 'stat').mockResolvedValue(/** @type {any} */({ size: 100, mtimeMs: 1_000_000 }));
        const info = await chats.getChatInfo(chatFile);
        expect(info.file_name).toBe('chat.jsonl');
        expect(info.chat_items).toBe(0);
        expect(info.mes).toBe('[The chat is empty]');
        expect(info.match).toBe(false);
    });

    test('rejects with the original error for non-ENOENT stat failures', async () => {
        const eacces = Object.assign(new Error('EACCES: permission denied'), { code: 'EACCES' });
        jest.spyOn(fs.promises, 'stat').mockRejectedValue(eacces);
        await expect(chats.getChatInfo(chatFile)).rejects.toThrow('EACCES');
    });

    test('resolves a degraded preview for a fully corrupted chat file', async () => {
        fs.writeFileSync(chatFile, 'not json at all\nstill not json');
        const info = await chats.getChatInfo(chatFile);
        expect(info.file_id).toBe('chat');
        expect(info.file_name).toBe('chat.jsonl');
        expect(info.chat_items).toBe(0);
        expect(info.mes).toBe('[The message is empty]');
        expect(info.match).toBe(true);
    });

    test('resolves a degraded preview when only the last line is unparseable', async () => {
        // e.g. a partially flushed write or an external edit truncated the final line
        fs.writeFileSync(chatFile, makeChatJsonl() + '\n' + '{"name": "User", "is_user": true, "mes": "Trunc');
        const info = await chats.getChatInfo(chatFile);
        expect(info.file_id).toBe('chat');
        expect(info.file_name).toBe('chat.jsonl');
        expect(info.chat_items).toBe(2);
        expect(info.mes).toBe('[The message is empty]');
        expect(info.match).toBe(true);
    });

    test('matcher still applies to intact messages when the last line is unparseable', async () => {
        fs.writeFileSync(chatFile, makeChatJsonl() + '\n' + '{"broken');
        const matching = await chats.getChatInfo(chatFile, {}, false, line => line.includes('Second'));
        expect(matching.match).toBe(true);
        expect(matching.file_name).toBe('chat.jsonl');
        const nonMatching = await chats.getChatInfo(chatFile, {}, false, line => line.includes('nope'));
        expect(nonMatching.match).toBe(false);
        expect(nonMatching.file_name).toBe('chat.jsonl');
    });

    test('indexes long chats across block boundaries and refreshes after replacement', async () => {
        const header = JSON.stringify({ chat_metadata: { title: '中文' } });
        const firstLine = header + ' '.repeat(64 * 1024 - 1 - Buffer.byteLength(header));
        const middle = JSON.stringify({ name: 'Char', mes: '中'.repeat(96 * 1024) });
        const tail = JSON.stringify({ name: 'Char', mes: '🌙', send_date: '2026-01-02T00:00:00.000Z' });
        fs.writeFileSync(chatFile, firstLine + '\r\n' + middle + '\r' + tail + '\n');
        const baseline = await chats.getChatInfo(chatFile, {}, true, () => true);
        expect(baseline).toMatchObject({ chat_items: 2, mes: '🌙', chat_metadata: { title: '中文' } });
        expect(await chats.getChatInfo(chatFile)).toMatchObject({ chat_items: 2, mes: '🌙' });
        expect(await chats.getChatInfo(chatFile, {}, true)).toEqual(baseline);

        const temporary = path.join(tmpDir, 'replacement.jsonl');
        fs.writeFileSync(temporary, firstLine + '\r\n' + middle + '\r' + tail.replace('🌙', '🌟') + '\n');
        const originalStat = fs.statSync(chatFile);
        fs.utimesSync(temporary, originalStat.atime, originalStat.mtime);
        fs.renameSync(temporary, chatFile);
        expect(await chats.getChatInfo(chatFile, {}, true)).toMatchObject({ chat_items: 2, mes: '🌟' });
        expect((await chats.getChatInfo(chatFile, {}, false, text => text.includes('中'))).match).toBe(true);
    });

    test('retains degraded preview and blank-tail semantics when indexed', async () => {
        const middle = JSON.stringify({ name: 'Char', mes: 'x'.repeat(256 * 1024) });
        const header = JSON.stringify({ chat_metadata: { note: true } });
        for (const tail of ['broken', '']) {
            fs.writeFileSync(chatFile, [header, middle, tail, ''].join('\n'));
            const baseline = await chats.getChatInfo(chatFile, {}, true, () => true);
            expect(await chats.getChatInfo(chatFile, {}, true)).toEqual(baseline);
            expect(await chats.getChatInfo(chatFile, {}, true)).toEqual(baseline);
        }
    });

    test('reuses the persisted offsets in a fresh process', async () => {
        const middle = JSON.stringify({ name: 'Char', mes: 'x'.repeat(512 * 1024) });
        fs.writeFileSync(chatFile, makeChatJsonl().replace('\n', '\n' + middle + '\n'));
        globalThis.DATA_ROOT = tmpDir;
        try {
            await chats.getChatInfo(chatFile, {}, true);
            const script = [
                "import fs from 'node:fs/promises';",
                'globalThis.DATA_ROOT = process.argv[1];',
                `const { readChatPreview } = await import(${JSON.stringify(new URL('../src/chat-line-index.js', import.meta.url).href)});`,
                'const open = fs.open;',
                'fs.open = async (...args) => {',
                '    const file = await open(...args);',
                '    if (args[0] === process.argv[2]) {',
                '        const read = file.read.bind(file);',
                '        file.read = (buffer, offset, length, position) => {',
                "            if (length >= 65536) throw new Error('unexpected full scan');",
                '            return read(buffer, offset, length, position);',
                '        };',
                '    }',
                '    return file;',
                '};',
                'console.log(JSON.stringify(await readChatPreview(process.argv[2], true)));',
            ].join('\n');
            const result = execFileSync(process.execPath, ['--input-type=module', '-e', script, tmpDir, chatFile], { encoding: 'utf8' });
            expect(JSON.parse(result)).toMatchObject({ itemCounter: 4 });
            expect(JSON.parse(JSON.parse(result).lastLine)).toMatchObject({ mes: 'Second message' });
        } finally {
            delete globalThis.DATA_ROOT;
        }
    });
});
