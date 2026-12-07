import fs from 'node:fs/promises';
import path from 'node:path';
import { createHash } from 'node:crypto';

import { adaptHelperEvents } from './helper-event-adapter.js';
import { getConfigValue, isPathUnderParent } from './util.js';

export const cacheExtensionAssets = !!getConfigValue('performance.cacheExtensionAssets', true, 'boolean');
export const cleanHelperEvents = !!getConfigValue('performance.tavernHelperEventCleanup', true, 'boolean');
const helperOrigin = 'https://github.com/N0VI028/JS-Slash-Runner';
const maxHelperBytes = 8 * 1024 * 1024;
const helperEntries = new Map();

function version(stat) {
    return `${stat.dev}:${stat.ino}:${stat.size}:${stat.mtimeNs}:${stat.ctimeNs}`;
}

export function extensionCacheHeaders(response, privacy) {
    if (cacheExtensionAssets) response.setHeader('Cache-Control', `${privacy}, no-cache`);
    if (privacy === 'private') response.vary('Cookie');
}

export function setPrivateExtensionHeaders(response, file, stat) {
    extensionCacheHeaders(response, 'private');
    const etag = createHash('sha256').update(file).update(version(stat)).digest('hex');
    response.setHeader('ETag', `"${etag}"`);
}

export async function serveHelperEntry(response, directory, relativeFile, privacy) {
    if (!cleanHelperEvents || path.basename(relativeFile) !== 'index.js' || path.basename(path.dirname(relativeFile)) !== 'dist') return false;
    try {
        const root = await fs.realpath(directory);
        const file = await fs.realpath(path.join(directory, relativeFile));
        const manifest = await fs.realpath(path.resolve(path.dirname(file), '..', 'manifest.json'));
        if (!isPathUnderParent(root, file) || !isPathUnderParent(root, manifest)) return false;
        const [fileStat, manifestStat] = await Promise.all([fs.stat(file, { bigint: true }), fs.stat(manifest, { bigint: true })]);
        if (!fileStat.isFile() || !manifestStat.isFile() || fileStat.size > maxHelperBytes || manifestStat.size > 65536) return false;
        const revision = `${version(fileStat)}:${version(manifestStat)}`;
        let entry = helperEntries.get(file);
        if (entry?.revision !== revision) {
            const metadata = JSON.parse(await fs.readFile(manifest, 'utf8'));
            if (metadata?.homePage !== helperOrigin || metadata.js !== 'dist/index.js') return false;
            const source = await fs.readFile(file, 'utf8');
            const result = adaptHelperEvents(source);
            if (revision !== `${version(await fs.stat(file, { bigint: true }))}:${version(await fs.stat(manifest, { bigint: true }))}`) return false;
            const body = result.supported ? result.source : null;
            const etag = body && createHash('sha256').update(file).update(body).digest('hex');
            entry = { revision, body, etag };
            if (helperEntries.size >= 4) helperEntries.delete(helperEntries.keys().next().value);
            helperEntries.set(file, entry);
        }
        if (entry.body === null) return false;
        extensionCacheHeaders(response, privacy);
        response.setHeader('ETag', `"${entry.etag}"`);
        response.type('js').send(entry.body);
        return true;
    } catch {
        return false;
    }
}
