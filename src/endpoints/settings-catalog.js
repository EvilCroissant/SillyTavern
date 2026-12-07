import fs from 'node:fs';
import path from 'node:path';

import express from 'express';
import sanitize from 'sanitize-filename';

import { ENTITY_COLLECTIONS, EntityCatalogRegistry } from '../entity-catalog.js';
import { getConfigValue } from '../util.js';

export const lazyPresetsEnabled = !!getConfigValue('performance.lazyLoadPresets', false, 'boolean');
export const lazyQuickRepliesEnabled = !!getConfigValue('performance.lazyLoadQuickReplies', false, 'boolean');

export const router = express.Router();
let registry;

export async function disposeSettingsCatalog() {
    await registry?.dispose();
    registry = undefined;
}

function getRegistry() {
    if (!registry) {
        const cacheRoot = path.resolve(globalThis.DATA_ROOT, '_cache', 'settings-catalog');
        fs.mkdirSync(cacheRoot, { recursive: true, mode: 0o700 });
        registry = new EntityCatalogRegistry({
            cacheRoot,
            qrSaveId: name => typeof name === 'string' ? sanitize(`${name}.json`) : null,
            projectionRevision: '2',
        });
    }
    return registry;
}

for (const action of ['status', 'query', 'get']) {
    const method = action === 'status' ? 'get' : 'post';
    router[method](`/:collection/${action}`, async (request, response) => {
        const { collection } = request.params;
        if (!Object.hasOwn(ENTITY_COLLECTIONS, collection)) return response.sendStatus(404);
        if (!(collection === 'quickreplies' ? lazyQuickRepliesEnabled : lazyPresetsEnabled)) return response.sendStatus(503);

        response.set('Cache-Control', 'private, no-store');
        const controller = new AbortController();
        const abort = () => controller.abort();
        response.once('close', abort);
        try {
            const catalog = await getRegistry().forUser(request.user, collection);
            if (action === 'status') {
                const result = await catalog.status();
                if (!response.destroyed) response.json(result);
            } else if (action === 'get') {
                const result = await catalog.get(request.body, { signal: controller.signal });
                if (!response.destroyed) response.json(result);
            } else {
                const result = await catalog.query(request.body);
                if (!response.destroyed) response.status(result.status).json(result.body);
            }
        } catch (error) {
            if (response.destroyed) return;
            if (!error.status || error.status >= 500) console.error('Settings catalog:', error);
            response.status(error.status ?? 500).json({ code: error.status ? error.code : 'CATALOG_ERROR' });
        } finally {
            response.off('close', abort);
        }
    });
}
