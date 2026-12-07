import fs from 'node:fs';
import { Buffer } from 'node:buffer';
import * as zlib from 'node:zlib';
import { crc32 } from 'crc';
import PNGtext from 'png-chunk-text';
import encode from './png/encode.js';

const pngSignature = Buffer.from([0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
const calculateCrc = zlib.crc32 ?? crc32;
const largePngThreshold = 4 * 1024 * 1024;
const pngReadBlockSize = 1024 * 1024;
const maxConcurrentLargePngReads = 2;
/** @type {Array<() => void>} */
const largePngWaiters = [];
let activeLargePngReads = 0;

/**
 * Visits the PNG's chunks in order. Returned data is a view of the original buffer.
 * @param {Uint8Array} png PNG image buffer
 */
function* readChunks(png) {
    const image = Buffer.from(png.buffer, png.byteOffset, png.byteLength);
    if (!image.subarray(0, pngSignature.length).equals(pngSignature)) {
        throw new Error('Invalid .png file header');
    }

    for (let offset = pngSignature.length; offset + 12 <= image.length;) {
        const size = image.readUInt32BE(offset);
        const nameOffset = offset + 4;
        const dataOffset = offset + 8;
        const dataEnd = dataOffset + size;
        const end = dataEnd + 4;
        if (end > image.length) {
            throw new Error('Truncated PNG chunk');
        }

        const name = image.toString('latin1', nameOffset, dataOffset);
        if (offset === pngSignature.length && name !== 'IHDR') {
            throw new Error('IHDR header missing');
        }

        const data = image.subarray(dataOffset, dataEnd);
        if (name === 'IEND') {
            yield { name, data: data.subarray(0, 0), offset, end };
            return;
        }
        if (calculateCrc(image.subarray(nameOffset, dataEnd)) !== image.readUInt32BE(dataEnd)) {
            throw new Error(`CRC values for ${name} header do not match, PNG file is likely corrupted`);
        }
        yield { name, data, offset, end };
        offset = end;
    }

    throw new Error('.png file ended prematurely: no IEND header was found');
}

/** @param {Buffer} data PNG tEXt chunk data */
function readTextChunk(data) {
    const separator = data.indexOf(0);
    const keywordLength = separator === -1 ? data.length : separator;
    const content = data.subarray(separator === -1 ? data.length : separator + 1);
    if (content.includes(0)) {
        throw new Error('Invalid NULL character found. 0x00 character is not permitted in tEXt content');
    }
    return { keyword: readTextKeyword(data, keywordLength), content };
}

/**
 * @param {Buffer} data Start of a PNG tEXt chunk
 * @param {number} length Length of the keyword
 */
function readTextKeyword(data, length) {
    return length === 4 || length === 5 ? data.toString('latin1', 0, length).toLowerCase() : '';
}

/** @param {Buffer|undefined} content Base64-encoded character metadata */
function decodeMetadata(content) {
    if (!content) throw new Error('No PNG metadata.');
    return Buffer.from(content.toString('latin1'), 'base64').toString('utf8');
}

/**
 * Reads a fixed range, retrying short reads on the same descriptor.
 * @param {import('node:fs/promises').FileHandle} file
 * @param {Buffer} buffer
 * @param {number} position
 */
async function readRange(file, buffer, position) {
    for (let offset = 0; offset < buffer.length;) {
        const { bytesRead } = await file.read(buffer, offset, buffer.length - offset, position + offset);
        if (bytesRead === 0) throw new Error('Truncated PNG chunk');
        offset += bytesRead;
    }
    return buffer;
}

/**
 * Verifies a large PNG in bounded blocks and reads back just the selected text.
 * @param {import('node:fs/promises').FileHandle} file
 * @param {number} size
 */
async function readLargePng(file, size) {
    const scratch = Buffer.allocUnsafe(pngReadBlockSize);
    const signature = await readRange(file, scratch.subarray(0, pngSignature.length), 0);
    if (!signature.equals(pngSignature)) throw new Error('Invalid .png file header');

    let chara;
    let ccv3;
    for (let offset = pngSignature.length; offset + 12 <= size;) {
        const header = await readRange(file, scratch.subarray(0, 8), offset);
        const length = header.readUInt32BE(0);
        const name = header.toString('latin1', 4);
        const dataOffset = offset + 8;
        const dataEnd = dataOffset + length;
        if (dataEnd + 4 > size) throw new Error('Truncated PNG chunk');
        if (offset === pngSignature.length && name !== 'IHDR') throw new Error('IHDR header missing');
        if (name === 'IEND') {
            const selected = ccv3 ?? chara;
            return decodeMetadata(selected && await readRange(file, Buffer.allocUnsafe(selected.length), selected.offset));
        }

        let checksum = calculateCrc(header.subarray(4));
        let separator = -1;
        let keyword = '';
        let invalidText = false;
        for (let start = 0; start < length;) {
            const block = await readRange(file, scratch.subarray(0, Math.min(scratch.length, length - start)), dataOffset + start);
            // The JS fallback treats an explicit zero as an unfinalized CRC.
            checksum = calculateCrc(block, checksum || undefined);
            if (name === 'tEXt' && !invalidText) {
                if (separator === -1) {
                    const index = block.indexOf(0);
                    if (index !== -1) {
                        separator = start + index;
                        if (start === 0) keyword = readTextKeyword(block, index);
                    } else if (start === 0 && block.length === length) {
                        keyword = readTextKeyword(block, length);
                    }
                }
                invalidText = separator !== -1 && block.indexOf(0, Math.max(0, separator - start + 1)) !== -1;
            }
            start += block.length;
        }

        const expected = (await readRange(file, scratch.subarray(0, 4), dataEnd)).readUInt32BE(0);
        if (checksum !== expected) {
            throw new Error(`CRC values for ${name} header do not match, PNG file is likely corrupted`);
        }
        if (invalidText) {
            throw new Error('Invalid NULL character found. 0x00 character is not permitted in tEXt content');
        }
        if (keyword === 'chara' || keyword === 'ccv3') {
            const textStart = separator === -1 ? length : separator + 1;
            const text = { offset: dataOffset + textStart, length: length - textStart };
            if (keyword === 'chara') chara ??= text;
            else ccv3 ??= text;
        }
        offset = dataEnd + 4;
    }
    throw new Error('.png file ended prematurely: no IEND header was found');
}

/**
 * Limits concurrent allocations for large decoded cards across requests.
 * @param {string} cardUrl
 */
async function parseLargePng(cardUrl) {
    if (activeLargePngReads < maxConcurrentLargePngReads) {
        activeLargePngReads++;
    } else {
        await new Promise(resolve => largePngWaiters.push(resolve));
    }

    try {
        const file = await fs.promises.open(cardUrl, 'r');
        try {
            const before = await file.stat({ bigint: true });
            const metadata = await readLargePng(file, Number(before.size));
            const after = await file.stat({ bigint: true });
            if (before.size !== after.size || before.mtimeNs !== after.mtimeNs || before.ctimeNs !== after.ctimeNs) {
                throw new Error('PNG file changed while it was being read');
            }
            return metadata;
        } finally {
            await file.close();
        }
    } finally {
        const next = largePngWaiters.shift();
        if (next) next();
        else activeLargePngReads--;
    }
}

/**
 * Removes only character text chunks before passing the image to an avatar decoder.
 * @param {Buffer} image Image buffer, which may be of a different format
 * @returns {Buffer} Image without character metadata, or the original buffer
 */
export function stripCharacterMetadata(image) {
    if (!image.subarray(0, pngSignature.length).equals(pngSignature)) {
        return image;
    }

    const parts = [];
    let start = 0;
    for (const { name, data, offset, end } of readChunks(image)) {
        if (name !== 'tEXt') continue;

        // Only the keyword is needed for avatar decoding.
        const prefix = data.toString('latin1', 0, Math.min(data.length, 6)).toLowerCase();
        if (prefix.startsWith('chara\0') || prefix.startsWith('ccv3\0')) {
            parts.push(image.subarray(start, offset));
            start = end;
        }
    }
    if (parts.length === 0) return image;

    parts.push(image.subarray(start));
    return Buffer.concat(parts);
}

/**
 * Writes V2 and, when the data can be converted, V3 character metadata.
 * @param {Uint8Array} image PNG image buffer
 * @param {string} data Character data to write
 * @returns {Buffer} PNG image buffer with metadata
 */
export const write = (image, data) => {
    const chunks = [];
    for (const chunk of readChunks(image)) {
        if (chunk.name === 'tEXt') {
            const { keyword } = readTextChunk(chunk.data);
            if (keyword === 'chara' || keyword === 'ccv3') continue;
        }
        chunks.push(chunk);
    }

    const base64EncodedData = Buffer.from(data, 'utf8').toString('base64');
    chunks.splice(-1, 0, PNGtext.encode('chara', base64EncodedData));

    try {
        const v3Data = JSON.parse(data);
        v3Data.spec = 'chara_card_v3';
        v3Data.spec_version = '3.0';
        const v3Base64 = Buffer.from(JSON.stringify(v3Data), 'utf8').toString('base64');
        chunks.splice(-1, 0, PNGtext.encode('ccv3', v3Base64));
    } catch {
        // V2 metadata can still be written if conversion fails.
    }

    return encode(chunks);
};

/**
 * Reads the first V3 or V2 character metadata chunk, preferring V3.
 * @param {Uint8Array} image PNG image buffer
 * @returns {string} Character data
 */
export const read = (image) => {
    let ccv3;
    let chara;
    for (const { name, data } of readChunks(image)) {
        if (name !== 'tEXt') continue;

        const { keyword, content } = readTextChunk(data);
        if (keyword === 'ccv3') ccv3 ??= content;
        if (keyword === 'chara') chara ??= content;
    }

    return decodeMetadata(ccv3 ?? chara);
};

/**
 * Parses a card image and returns the character metadata.
 * @param {string} cardUrl Path to the card image
 * @param {string} format File format
 * @returns {Promise<string>} Character data
 */
export const parse = async (cardUrl, format = 'png') => {
    if (format !== 'png') throw new Error('Unsupported format');
    const file = await fs.promises.open(cardUrl, 'r');
    try {
        const stat = await file.stat();
        if (stat.size < largePngThreshold) {
            return read(await file.readFile());
        }
    } finally {
        await file.close();
    }
    return parseLargePng(cardUrl);
};
