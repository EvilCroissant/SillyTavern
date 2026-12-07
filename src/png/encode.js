import { Buffer } from 'node:buffer';
import * as zlib from 'node:zlib';
import { crc32 } from 'crc';

const calculateCrc = zlib.crc32 ?? crc32;

/**
 * Encodes PNG chunks into a PNG file format buffer.
 * @param {Array<{ name: string; data: Uint8Array }>} chunks Array of PNG chunks
 * @returns {Buffer} Encoded PNG data
 * @copyright Based on https://github.com/hughsk/png-chunks-encode (MIT)
 */
export default function encode(chunks) {
    let totalSize = 8;
    let idx = totalSize;

    for (let i = 0; i < chunks.length; i++) {
        totalSize += chunks[i].data.length;
        totalSize += 12;
    }

    const output = Buffer.alloc(totalSize);

    output[0] = 0x89;
    output[1] = 0x50;
    output[2] = 0x4E;
    output[3] = 0x47;
    output[4] = 0x0D;
    output[5] = 0x0A;
    output[6] = 0x1A;
    output[7] = 0x0A;

    for (let i = 0; i < chunks.length; i++) {
        const { name, data } = chunks[i];
        const size = data.length;
        output.writeUInt32BE(size, idx);
        const nameOffset = idx + 4;
        const dataOffset = nameOffset + 4;
        const dataEnd = dataOffset + size;
        output.write(name, nameOffset, 4, 'latin1');
        output.set(data, dataOffset);
        idx = output.writeUInt32BE(calculateCrc(output.subarray(nameOffset, dataEnd)), dataEnd);
    }

    return output;
}
