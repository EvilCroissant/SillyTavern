// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
import fs from 'node:fs';
import path from 'node:path';
import { createHash } from 'node:crypto';

const failure = (code) => Object.assign(new Error(code), { status: 500, code });

/** The caller supplies an existing service-owned tree, never a user-writable tree. */
export function requireTrustedCacheRoot(cacheRoot) {
    if (typeof cacheRoot !== 'string' || !path.isAbsolute(cacheRoot)) throw failure('TRUSTED_CACHE_ROOT_REQUIRED');
    return path.resolve(cacheRoot);
}

export function userIndexStorage(cacheRoot, userRoot) {
    requireTrustedCacheRoot(cacheRoot);
    const user = fs.realpathSync(userRoot);
    const configured = path.relative(user, path.resolve(cacheRoot));
    if (!configured || (configured !== '..' && !configured.startsWith(`..${path.sep}`) && !path.isAbsolute(configured)))
        throw failure('UNSAFE_ENTITY_CACHE_ROOT');
    const rootStat = fs.lstatSync(cacheRoot);
    if (!rootStat.isDirectory() || rootStat.isSymbolicLink()) throw failure('UNSAFE_ENTITY_CACHE_ROOT');
    const root = fs.realpathSync(cacheRoot);
    const relative = path.relative(user, root);
    if (!relative || (relative !== '..' && !relative.startsWith(`..${path.sep}`) && !path.isAbsolute(relative))) {
        throw failure('UNSAFE_ENTITY_CACHE_ROOT');
    }
    // An opaque namespace, not a content-integrity digest. No user path is appended.
    const key = createHash('sha256').update(user).digest('hex');
    return { root, key, directory: path.join(root, key) };
}
