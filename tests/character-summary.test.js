import { afterAll, beforeAll, expect, jest, test } from '@jest/globals';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { write } from '../src/character-card-parser.js';
import { setConfigFilePath } from '../src/util.js';

const avatar = fs.readFileSync(new URL('../public/img/ai4.png', import.meta.url));
let root;
let mediaFile;
let chatFile;
let server;
let baseUrl;
let diskCache;

function makeCard(name) {
    return write(avatar, JSON.stringify({
        spec: 'chara_card_v3',
        spec_version: '3.0',
        name,
        chat: 'saved-chat',
        data: { name, description: 'x'.repeat(192 * 1024), creator_notes: 'Full notes', tags: ['Test'] },
    }));
}

beforeAll(async () => {
    root = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), 'st-character-summary-')));
    globalThis.DATA_ROOT = root;
    const config = path.join(root, 'config.yaml');
    fs.writeFileSync(config, 'performance:\n  lazyLoadCharacters: true\n  useDiskCache: true\n');
    setConfigFilePath(config);
    const directories = { characters: path.join(root, 'characters'), chats: path.join(root, 'chats') };
    mediaFile = path.join(directories.characters, 'card.png');
    chatFile = path.join(directories.chats, 'card', 'saved-chat.jsonl');
    fs.mkdirSync(directories.characters);
    fs.mkdirSync(path.dirname(chatFile), { recursive: true });
    fs.writeFileSync(mediaFile, makeCard('First'));
    fs.writeFileSync(chatFile, 'chat');

    const { default: express } = await import('express');
    const characters = await import('../src/endpoints/characters.js');
    diskCache = characters.diskCache;
    const app = express();
    app.use(express.json());
    app.use((request, _response, next) => {
        request.user = { profile: { handle: 'summary' }, directories };
        next();
    });
    app.use(characters.router);
    server = app.listen(0, '127.0.0.1');
    await new Promise(resolve => server.once('listening', resolve));
    baseUrl = `http://127.0.0.1:${server.address().port}`;
});

afterAll(async () => {
    diskCache?.dispose();
    if (server) await new Promise(resolve => server.close(resolve));
    if (root) fs.rmSync(root, { recursive: true, force: true });
    delete globalThis.DATA_ROOT;
});

async function post(route, body = {}) {
    const response = await fetch(baseUrl + route, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
    });
    expect(response.status).toBe(200);
    return await response.json();
}

test('reuses only the shallow summary and detects a card replacement with the same mtime', async () => {
    const [first] = await post('/all');
    expect(first).toMatchObject({
        shallow: true, name: 'First', avatar: 'card.png', chat: 'saved-chat', chat_size: 4,
        data: { creator_notes: 'Full notes', tags: ['Test'] },
    });
    expect(first.json_data).toBeUndefined();
    expect(first.data.description).toBeUndefined();
    const cacheFiles = fs.readdirSync(diskCache.cachePath);
    expect(cacheFiles).toHaveLength(1);
    expect(cacheFiles[0]).toMatch(/\.summary\.json$/);
    expect(fs.statSync(path.join(diskCache.cachePath, cacheFiles[0])).size).toBeLessThan(1024);

    // The chat is independent of the card summary and must be updated on a hit.
    fs.appendFileSync(chatFile, ' updated');
    const open = jest.spyOn(fs.promises, 'open');
    try {
        const [warm] = await post('/all');
        expect(warm).toEqual({ ...first, chat_size: 12, date_last_chat: fs.statSync(chatFile).mtimeMs });
        expect(open.mock.calls.some(([filename]) => filename === mediaFile)).toBe(false);
    } finally {
        open.mockRestore();
    }

    const stat = fs.statSync(mediaFile);
    const replacement = mediaFile + '.next';
    fs.writeFileSync(replacement, makeCard('Other'));
    fs.utimesSync(replacement, stat.atime, stat.mtime);
    fs.renameSync(replacement, mediaFile);
    const [updated] = await post('/all');
    expect(updated.name).toBe('Other');

    const full = await post('/get', { avatar_url: 'card.png' });
    expect(full.name).toBe('Other');
    expect(full.data.description).toHaveLength(192 * 1024);
    expect(typeof full.json_data).toBe('string');
});
