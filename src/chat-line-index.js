import fs from 'node:fs/promises';
import { createHash } from 'node:crypto';
import path from 'node:path';
import writeFileAtomic from 'write-file-atomic';

export const minimumIndexedChatSize = 256 * 1024;
const blockSize = 64 * 1024;
const maxEntries = 2048;

/** @typedef {{ start: number, length: number }} LineRange */
/** @typedef {{ version: string, itemCounter: number, first: LineRange, last: LineRange }} LineIndex */
/** @type {Map<string, LineIndex>} */
const indexes = new Map();

/** @param {import('node:fs').BigIntStats} stat */
function fileVersion(stat) {
    return `1:${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}`;
}

/** @param {string} filePath */
function getIndexPath(filePath) {
    if (typeof globalThis.DATA_ROOT !== 'string') return null;
    const hash = createHash('sha256').update(path.resolve(filePath)).digest('hex');
    return path.join(globalThis.DATA_ROOT, '_cache', 'chat-line-index', hash.slice(0, 2), hash.slice(2) + '.json');
}

/**
 * @param {string} cachePath
 * @param {string} version
 * @param {number} size
 * @returns {Promise<LineIndex|null>}
 */
async function readSavedIndex(cachePath, version, size) {
    try {
        const { size: indexSize } = await fs.stat(cachePath);
        if (indexSize > 4096) return null;
        const index = JSON.parse(await fs.readFile(cachePath, 'utf8'));
        const validRange = range => range && Number.isSafeInteger(range.start) && Number.isSafeInteger(range.length)
            && range.start >= 0 && range.length >= 0 && range.start <= size - range.length;
        if (index?.version === version && Number.isSafeInteger(index.itemCounter) && index.itemCounter > 0
            && index.itemCounter <= size && index.first?.start === 0 && validRange(index.first) && validRange(index.last)) {
            return index;
        }
    } catch {
        // A missing, unreadable, or outdated index can be rebuilt from the chat.
    }
    return null;
}

/** @param {string} cachePath @param {LineIndex} index */
async function saveIndex(cachePath, index) {
    try {
        await fs.mkdir(path.dirname(cachePath), { recursive: true, mode: 0o700 });
        await writeFileAtomic(cachePath, JSON.stringify(index), { mode: 0o600, fsync: false });
    } catch {
        // A read-only cache directory still permits in-process reuse.
    }
}

/**
 * @param {import('node:fs/promises').FileHandle} file
 * @param {Buffer} buffer
 * @param {number} length
 * @param {number} position
 */
async function readRange(file, buffer, length, position) {
    let offset = 0;
    while (offset < length) {
        const { bytesRead } = await file.read(buffer, offset, length - offset, position + offset);
        if (bytesRead === 0) return false;
        offset += bytesRead;
    }
    return true;
}

/**
 * Finds line boundaries without constructing the intervening message strings.
 * @param {import('node:fs/promises').FileHandle} file
 * @param {number} size
 * @param {string} version
 * @returns {Promise<LineIndex|null>}
 */
async function scanLines(file, size, version) {
    const buffer = Buffer.allocUnsafe(blockSize);
    const index = { version, itemCounter: 0, first: { start: 0, length: 0 }, last: { start: 0, length: 0 } };
    let start = 0;
    let previousCR = false;
    const endLine = end => {
        index.last.start = start;
        index.last.length = end - start;
        if (index.itemCounter === 0) Object.assign(index.first, index.last);
        index.itemCounter++;
    };

    for (let position = 0; position < size;) {
        const length = Math.min(blockSize, size - position);
        if (!await readRange(file, buffer, length, position)) return null;
        const block = buffer.subarray(0, length);
        // CRLF may straddle two blocks.
        let offset = previousCR && block[0] === 10 ? 1 : 0;
        start += offset;
        let cr = block.indexOf(13, offset);
        let lf = block.indexOf(10, offset);
        while (cr !== -1 || lf !== -1) {
            const hasCR = cr !== -1 && (lf === -1 || cr < lf);
            const newline = hasCR ? cr : lf;
            endLine(position + newline);
            offset = newline + (hasCR && lf === newline + 1 ? 2 : 1);
            start = position + offset;
            if (hasCR) cr = block.indexOf(13, offset);
            if (lf !== -1 && lf < offset) lf = block.indexOf(10, offset);
        }
        previousCR = block[length - 1] === 13;
        position += length;
    }
    if (start < size) endLine(size);
    return index;
}

/**
 * @param {import('node:fs/promises').FileHandle} file
 * @param {LineRange} line
 */
async function readLine(file, line) {
    if (line.length === 0) return '';
    const buffer = Buffer.allocUnsafe(line.length);
    if (!await readRange(file, buffer, line.length, line.start)) return null;
    return buffer.toString('utf8');
}

/**
 * Gets the preview lines and message count of an unchanged chat file.
 * @param {string} filePath
 * @param {boolean} withMetadata
 */
export async function readChatPreview(filePath, withMetadata) {
    const file = await fs.open(filePath, 'r');
    try {
        const stat = await file.stat({ bigint: true });
        const size = Number(stat.size);
        if (!stat.isFile() || size < minimumIndexedChatSize || !Number.isSafeInteger(size)) return null;

        const version = fileVersion(stat);
        let index = indexes.get(filePath);
        let cachePath;
        let built = false;
        if (index?.version !== version) {
            cachePath = getIndexPath(filePath);
            index = cachePath ? await readSavedIndex(cachePath, version, size) : null;
            if (!index) {
                index = await scanLines(file, size, version);
                built = true;
            }
        }
        if (!index) return null;

        const lastLine = await readLine(file, index.last);
        const firstLine = !withMetadata || index.itemCounter === 1
            ? lastLine
            : await readLine(file, index.first);
        if (firstLine === null || lastLine === null) return null;

        // A save can replace the file while the descriptor still points to the old inode.
        if (fileVersion(await fs.stat(filePath, { bigint: true })) !== version) return null;

        indexes.delete(filePath);
        indexes.set(filePath, index);
        if (indexes.size > maxEntries) indexes.delete(indexes.keys().next().value);
        if (built && cachePath) await saveIndex(cachePath, index);
        return { firstLine, lastLine, itemCounter: index.itemCounter };
    } finally {
        await file.close();
    }
}
