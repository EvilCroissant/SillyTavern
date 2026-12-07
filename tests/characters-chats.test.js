import { afterAll, beforeAll, describe, expect, jest, test } from '@jest/globals';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

// The character and chat routes read these values while importing their modules.
process.env.SILLYTAVERN_PERFORMANCE_MEMORYCACHECAPACITY = '100mb';
process.env.SILLYTAVERN_PERFORMANCE_LAZYLOADCHARACTERS = 'false';
process.env.SILLYTAVERN_PERFORMANCE_USEDISKCACHE = 'false';
process.env.SILLYTAVERN_BACKUPS_CHAT_ENABLED = 'false';
process.env.SILLYTAVERN_BACKUPS_CHAT_MAXTOTALBACKUPS = '-1';
process.env.SILLYTAVERN_BACKUPS_CHAT_THROTTLEINTERVAL = '0';
process.env.SILLYTAVERN_BACKUPS_CHAT_CHECKINTEGRITY = 'true';

const testDirectory = fs.mkdtempSync(path.join(os.tmpdir(), 'st-characters-chats-'));
const configPath = path.join(testDirectory, 'config.yaml');
fs.writeFileSync(configPath, '{}\n');
const { setConfigFilePath } = await import('../src/util.js');
setConfigFilePath(configPath);

let server;
let baseUrl;
let directories;

function writeChat(fileName, message) {
    const data = [
        JSON.stringify({ user_name: 'User', character_name: 'Char', chat_metadata: {} }),
        JSON.stringify({ name: 'Char', mes: message, send_date: '2026-01-01T00:00:00.000Z' }),
    ].join('\n');
    fs.writeFileSync(path.join(directories.chats, 'char', fileName), data);
}

beforeAll(async () => {
    const root = path.join(testDirectory, 'user');
    directories = {
        root,
        characters: path.join(root, 'characters'),
        chats: path.join(root, 'chats'),
        groupChats: path.join(root, 'group chats'),
        worlds: path.join(root, 'worlds'),
    };
    fs.mkdirSync(path.join(directories.chats, 'char'), { recursive: true });
    fs.mkdirSync(directories.characters, { recursive: true });
    fs.mkdirSync(directories.groupChats);
    fs.mkdirSync(directories.worlds);

    for (let index = 0; index < 16; index++) {
        writeChat(`chat-${index}.jsonl`, `Message ${index}`);
    }

    const { default: express } = await import('express');
    const { router } = await import('../src/endpoints/characters.js');
    const { router: chatRouter } = await import('../src/endpoints/chats.js');
    const { router: worldInfoRouter } = await import('../src/endpoints/worldinfo.js');
    const app = express();
    app.use(express.json());
    app.use((request, _response, next) => {
        request.user = { profile: { handle: 'test-user' }, directories };
        next();
    });
    app.use('/api/chats', chatRouter);
    app.use('/api/worldinfo', worldInfoRouter);
    app.use(router);
    server = app.listen(0, '127.0.0.1');
    await new Promise(resolve => server.once('listening', resolve));
    baseUrl = `http://127.0.0.1:${server.address().port}`;
});

async function post(route, body) {
    return fetch(baseUrl + route, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
    });
}

test('world-info name listing skips file contents and preserves the detailed list', async () => {
    const world = path.join(directories.worlds, 'book.json');
    fs.writeFileSync(world, JSON.stringify({ name: 'Title', extensions: { enabled: true }, entries: {} }));
    fs.writeFileSync(path.join(directories.worlds, 'note.txt'), 'ignored');
    fs.mkdirSync(path.join(directories.worlds, 'folder.json'));

    const read = jest.spyOn(fs.promises, 'readFile');
    try {
        const names = await post('/api/worldinfo/list', { namesOnly: true });
        expect(names.status).toBe(200);
        expect(await names.json()).toEqual(['book']);
        expect(read).not.toHaveBeenCalled();

        const detailed = await post('/api/worldinfo/list', {});
        expect(detailed.status).toBe(200);
        expect(await detailed.json()).toEqual([{ file_id: 'book', name: 'Title', extensions: { enabled: true } }]);
        expect(read).toHaveBeenCalledWith(world, 'utf8');
    } finally {
        read.mockRestore();
    }
});

test('revalidates private world-info responses and detects atomic replacements', async () => {
    const file = path.join(directories.worlds, 'cached.json');
    const replacement = file + '.next';
    const original = { entries: { 0: { content: 'first' } } };
    const changed = { entries: { 0: { content: 'other' } } };
    const url = baseUrl + '/api/worldinfo/get?name=cached';
    try {
        fs.writeFileSync(file, JSON.stringify(original));
        const initial = await fetch(url);
        expect(initial.status).toBe(200);
        expect(initial.headers.get('Cache-Control')).toBe('private, no-cache');
        expect(initial.headers.get('Vary')).toContain('Cookie');
        expect(initial.headers.get('Vary')).toContain('Authorization');
        const etag = initial.headers.get('ETag');
        expect(etag).toBeTruthy();
        expect(await initial.json()).toEqual(original);

        const revalidated = await fetch(url, { headers: { 'If-None-Match': etag, 'Cache-Control': 'max-age=0' } });
        expect(revalidated.status).toBe(304);
        const stat = fs.statSync(file);
        fs.writeFileSync(replacement, JSON.stringify(changed));
        fs.utimesSync(replacement, stat.atime, stat.mtime);
        fs.renameSync(replacement, file);

        const updated = await fetch(url, { headers: { 'If-None-Match': etag, 'Cache-Control': 'max-age=0' } });
        expect(updated.status).toBe(200);
        expect(updated.headers.get('ETag')).not.toBe(etag);
        expect(await updated.json()).toEqual(changed);
        expect(await (await post('/api/worldinfo/get', { name: 'cached' })).json()).toEqual(changed);
    } finally {
        fs.rmSync(file, { force: true });
        fs.rmSync(replacement, { force: true });
    }
});

test.each([
    ['/api/chats/get', { avatar_url: 'char.png', file_name: 'streamed' }, () => path.join(directories.chats, 'char')],
    ['/api/chats/group/get', { id: 'streamed' }, () => directories.groupChats],
])('loads large legacy records through %s and rejects malformed tails', async (route, body, directory) => {
    const file = path.join(directory(), 'streamed.jsonl');
    const header = { chat_metadata: { title: '旧聊天' } };
    const message = { name: 'Char', mes: '文🌙'.repeat(100_000) };
    const contents = '\r\n\uFEFF' + JSON.stringify(header) + '\r\n  \n' + JSON.stringify(message);
    try {
        fs.writeFileSync(file, contents);
        const loaded = await post(route, body);
        expect(loaded.status).toBe(200);
        expect(loaded.headers.get('X-Chat-File-Exists')).toBe('true');
        expect(await loaded.json()).toEqual([header, message]);

        fs.appendFileSync(file, '\n{"broken"');
        const logged = jest.spyOn(console, 'error').mockImplementation(() => {});
        try {
            const malformed = await post(route, body);
            expect(malformed.status).toBe(500);
            await malformed.text();
        } finally {
            logged.mockRestore();
        }

        fs.unlinkSync(file);
        const missing = await post(route, body);
        expect(missing.status).toBe(200);
        expect(missing.headers.get('X-Chat-File-Exists')).toBe('false');
        expect(await missing.json()).toEqual([]);
    } finally {
        fs.rmSync(file, { force: true });
    }
});

afterAll(async () => {
    await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
    fs.rmSync(testDirectory, { recursive: true, force: true });
});

describe('POST /chats', () => {
    test('preserves every chat while limiting simultaneous file streams', async () => {
        const originalCreateReadStream = fs.createReadStream;
        let activeStreams = 0;
        let peakStreams = 0;
        const streamSpy = jest.spyOn(fs, 'createReadStream').mockImplementation((...args) => {
            const stream = originalCreateReadStream(...args);
            activeStreams++;
            peakStreams = Math.max(peakStreams, activeStreams);
            stream.once('close', () => activeStreams--);
            return stream;
        });

        const response = await fetch(`${baseUrl}/chats`, {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ avatar_url: 'char.png' }),
        });
        const body = await response.json();

        expect(response.status).toBe(200);
        expect(body).toHaveLength(16);
        expect(body).toEqual(expect.arrayContaining([
            expect.objectContaining({ file_name: 'chat-0.jsonl', mes: 'Message 0' }),
            expect.objectContaining({ file_name: 'chat-15.jsonl', mes: 'Message 15' }),
        ]));
        expect(peakStreams).toBeLessThanOrEqual(8);
        streamSpy.mockRestore();
    });

    test('shares indexed long-chat previews between the list and recents', async () => {
        const avatar = path.join(directories.characters, 'char.png');
        const file = path.join(directories.chats, 'char', 'long.jsonl');
        const header = JSON.stringify({ chat_metadata: { title: 'Long chat' } });
        const middle = JSON.stringify({ name: 'Char', mes: 'x'.repeat(256 * 1024) });
        const tail = JSON.stringify({ name: 'Char', mes: 'The end' });
        fs.writeFileSync(avatar, '');
        fs.writeFileSync(file, [header, middle, tail].join('\n'));

        const options = body => ({
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: JSON.stringify({ metadata: true, ...body }),
        });
        try {
            const list = await fetch(`${baseUrl}/chats`, options({ avatar_url: 'char.png' }));
            expect(list.status).toBe(200);
            const preview = (await list.json()).find(chat => chat.file_name === 'long.jsonl');
            expect(preview).toMatchObject({ chat_items: 2, mes: 'The end', chat_metadata: { title: 'Long chat' } });

            const recents = await fetch(`${baseUrl}/api/chats/recent`, options({ max: 1, pinned: [{ avatar: 'char.png', file_name: 'long.jsonl' }] }));
            expect(recents.status).toBe(200);
            expect(await recents.json()).toContainEqual({ ...preview, avatar: 'char.png' });
        } finally {
            fs.rmSync(avatar, { force: true });
            fs.rmSync(file, { force: true });
        }
    });
});
