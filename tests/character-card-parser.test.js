import { afterEach, beforeEach, expect, test } from '@jest/globals';
import fs from 'node:fs/promises';
import os from 'node:os';
import path from 'node:path';
import * as zlib from 'node:zlib';
import { crc32 } from 'crc';
import { parse, read, write } from '../src/character-card-parser.js';

const calculateCrc = zlib.crc32 ?? crc32;
const avatar = await fs.readFile(new URL('../public/img/ai4.png', import.meta.url));
let directory;
let card;

beforeEach(async () => {
    directory = await fs.mkdtemp(path.join(os.tmpdir(), 'st-png-parser-'));
    card = path.join(directory, 'card.png');
});

afterEach(async () => {
    await fs.rm(directory, { recursive: true, force: true });
});

function makeChunk(type, data) {
    const chunk = Buffer.allocUnsafe(data.length + 12);
    chunk.writeUInt32BE(data.length);
    chunk.write(type, 4, 'latin1');
    data.copy(chunk, 8);
    chunk.writeUInt32BE(calculateCrc(chunk.subarray(4, -4)), chunk.length - 4);
    return chunk;
}

function appendChunk(image, chunk) {
    return Buffer.concat([image.subarray(0, -12), chunk, image.subarray(-12)]);
}

test('large PNG extraction matches buffer extraction and preserves metadata priority', async () => {
    const description = '色🌙'.repeat(400_000);
    const image = write(avatar, JSON.stringify({ name: 'Char', description }));
    expect(image.length).toBeGreaterThan(4 * 1024 * 1024);
    await fs.writeFile(card, image);

    const result = await parse(card);
    expect(result === read(image)).toBe(true);
    expect(JSON.parse(result)).toMatchObject({ spec: 'chara_card_v3', name: 'Char' });
    expect(JSON.parse(result).description === description).toBe(true);
});

test('large PNGs enforce CRC, text validation and a complete IEND', async () => {
    const data = Buffer.alloc(4 * 1024 * 1024, 0x61);
    const image = write(avatar, 'legacy metadata');
    const ancillary = makeChunk('teSt', data);
    await fs.writeFile(card, appendChunk(image, ancillary));
    await expect(parse(card)).resolves.toBe('legacy metadata');

    ancillary[ancillary.length - 5] ^= 1;
    await fs.writeFile(card, appendChunk(image, ancillary));
    await expect(parse(card)).rejects.toThrow('CRC values for teSt');

    data[4] = 0;
    data[data.length - 1] = 0;
    await fs.writeFile(card, appendChunk(image, makeChunk('tEXt', data)));
    await expect(parse(card)).rejects.toThrow('Invalid NULL character');

    const padded = appendChunk(image, makeChunk('teSt', data));
    await fs.writeFile(card, padded.subarray(0, -1));
    await expect(parse(card)).rejects.toThrow('IEND header was found');
});

test('large PNG checksum can continue after a block with a zero CRC', async () => {
    const blockSize = 1024 * 1024;
    const data = Buffer.alloc(4 * blockSize, 0x61);
    // This suffix makes the CRC of "teSt" followed by the first block equal zero.
    Buffer.from('7d614ea3', 'hex').copy(data, blockSize - 4);
    expect(calculateCrc(Buffer.concat([Buffer.from('teSt'), data.subarray(0, blockSize)]))).toBe(0);
    const image = appendChunk(write(avatar, 'legacy metadata'), makeChunk('teSt', data));
    await fs.writeFile(card, image);
    await expect(parse(card)).resolves.toBe(read(image));
});
