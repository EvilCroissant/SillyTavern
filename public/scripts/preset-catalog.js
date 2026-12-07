// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
import { createEntityClient } from './entity-catalog.js';

const MODEL_FIELDS = {
    novelai: ['novelai_settings', 'novelai_setting_names'],
    openai: ['openai_settings', 'openai_setting_names'],
    textgen: ['textgenerationwebui_presets', 'textgenerationwebui_preset_names'],
    koboldai: ['koboldai_settings', 'koboldai_setting_names'],
};
const COLLECTIONS = [...Object.keys(MODEL_FIELDS), 'instruct', 'context', 'sysprompt', 'reasoning'];
const ALIASES = { novel: 'novelai', kobold: 'koboldai', koboldhorde: 'koboldai', textgenerationwebui: 'textgen' };
const collectionFor = (api) => ALIASES[api] || api;
const descriptor = (value) => value?.__tavernSprintPreset;

export function disposePresetCatalog() {
    globalThis.__tavernSprintPresetCatalog?.dispose();
    delete globalThis.__tavernSprintPresetCatalog;
}

/** Explicit declarations are never accepted as preset bodies. Native consumers hydrate before use. */
export async function activatePresetCatalog(data, { client, maxBytes = 32 * 1024 * 1024, ...clientOptions } = {}) {
    if (!data.lazyPresets) return null;
    // Caller-supplied transport is used by early startup, before the public ST context exists.
    client ??= createEntityClient(clientOptions);
    disposePresetCatalog();
    const settings = typeof data.settings === 'string' ? JSON.parse(data.settings) : data.settings || {};
    const selected = {
        novelai: (settings.nai_settings ?? settings).preset_settings_novel,
        openai: (settings.oai_settings ?? settings).preset_settings_openai,
        koboldai: (settings.kai_settings ?? settings).preset_settings,
        textgen: settings.textgenerationwebui_settings?.preset,
        instruct: settings.power_user?.instruct?.preset,
        context: settings.power_user?.context?.preset,
        sysprompt: settings.power_user?.sysprompt?.name,
        reasoning: settings.power_user?.reasoning?.name,
    };
    const resident = new Map(),
        pins = new Map(),
        active = new Map(),
        ready = new Map(),
        tokens = new Map(),
        controllers = new Map();
    const pending = new Map();
    let bodies = new WeakMap(),
        canonical = new WeakMap();
    let alive = true;
    const initialization = new AbortController();
    const cancelled = new Promise((resolve, reject) =>
        initialization.signal.addEventListener('abort', () => reject(initialization.signal.reason), { once: true }),
    );
    cancelled.catch(() => {});
    function check() {
        if (!alive) throw new DOMException('Preset catalog disposed', 'AbortError');
    }
    function trim() {
        let bytes = [...resident.values()].reduce((sum, entry) => sum + entry.bytes, 0);
        for (const [body, entry] of resident) {
            if (bytes <= maxBytes) break;
            if ([...pins.values()].includes(body) || entry.users || entry.dirty) continue;
            // Extensions may mutate native objects directly. Confirm dirtiness once, then retain until a successful save resets it.
            if (JSON.stringify(body) !== entry.baseline) {
                entry.dirty = true;
                continue;
            }
            for (const array of entry.arrays) {
                const index = array.indexOf(body);
                if (index !== -1) array[index] = entry.declaration;
            }
            resident.delete(body);
            bodies.delete(body);
            canonical.delete(entry.declaration);
            bytes -= entry.bytes;
        }
    }
    function touch(value, array) {
        const entry = bodies.get(value);
        if (entry) {
            entry.arrays.add(array);
            resident.delete(value);
            resident.set(value, entry);
        }
        return value;
    }
    async function hydrate(value, array, { signal } = {}) {
        check();
        signal?.throwIfAborted();
        const declaration = descriptor(value);
        if (!declaration) return touch(value, array);
        let body = canonical.get(value);
        if (!body) {
            // The entity client shares I/O but keeps each reader's cancellation independent.
            const result = await client.get(declaration.collection, declaration.id, { signal });
            check();
            signal?.throwIfAborted();
            body = canonical.get(value);
            if (!body) {
                body = MODEL_FIELDS[declaration.collection] ? JSON.parse(result.body) : result.body;
                if (!body || typeof body !== 'object' || Array.isArray(body)) throw new Error('预设正文不是有效对象');
                const baseline = JSON.stringify(body);
                const entry = { declaration: value, arrays: new Set(), baseline, bytes: baseline.length * 4, users: 0, dirty: false };
                resident.set(body, entry);
                bodies.set(body, entry);
                canonical.set(value, body);
            }
        }
        const index = array.indexOf(value);
        if (index !== -1) array[index] = body;
        return touch(body, array);
    }
    const runtime = {
        hydrate,
        assertActive: check,
        async read(value, array) {
            const body = await hydrate(value, array);
            check();
            trim();
            return body;
        },
        isDeclaration: (value) => Boolean(descriptor(value)),
        token: (api) => tokens.get(collectionFor(api)),
        isCurrent: (api, token) => alive && tokens.get(collectionFor(api)) === token,
        select(api, value, array, apply) {
            const collection = collectionFor(api),
                token = (tokens.get(collection) || 0) + 1;
            tokens.set(collection, token);
            controllers.get(collection)?.abort(new DOMException('A newer preset was selected', 'AbortError'));
            const controller = new AbortController();
            controllers.set(collection, controller);
            let resolveReady,
                rejectReady,
                applied = false;
            const readiness = new Promise((resolve, reject) => {
                resolveReady = resolve;
                rejectReady = reject;
            });
            readiness.catch(() => {});
            ready.set(collection, readiness);
            const markApplied = () => {
                applied = true;
                resolveReady();
            };
            const retained = bodies.get(value);
            if (retained) retained.users++;
            const job = (async () => {
                let entry;
                try {
                    const body = await hydrate(value, array, { signal: controller.signal });
                    check();
                    entry = bodies.get(body);
                    if (entry && entry !== retained) entry.users++;
                    if (!runtime.isCurrent(collection, token)) {
                        resolveReady();
                        return;
                    }
                    const oldPin = pins.get(collection);
                    pins.set(collection, body);
                    try {
                        const result = await apply(body, markApplied);
                        markApplied();
                        return result;
                    } catch (error) {
                        if (!applied && runtime.isCurrent(collection, token)) pins.set(collection, oldPin);
                        throw error;
                    }
                } catch (error) {
                    if (alive && !runtime.isCurrent(collection, token)) {
                        resolveReady();
                        return;
                    }
                    rejectReady(error);
                    throw error;
                } finally {
                    if (retained) retained.users--;
                    if (entry && entry !== retained) entry.users--;
                    trim();
                }
            })();
            active.set(collection, job);
            // DOM change handlers do not consume promises. Keep failure visible to barriers and users.
            job.catch((error) => {
                if (runtime.isCurrent(collection, token)) globalThis.toastr?.error(error.message, '预设未应用', { escapeHtml: true });
            });
            return job;
        },
        async pinCurrent(getManager) {
            await runtime.barrier();
            const currentKeys = {
                novel: 'preset_settings_novel',
                openai: 'preset_settings_openai',
                textgenerationwebui: 'preset',
                kobold: 'preset_settings',
                instruct: 'preset',
                context: 'preset',
                sysprompt: 'name',
                reasoning: 'name',
            };
            for (const [api, key] of Object.entries(currentKeys)) {
                const manager = getManager(api);
                if (!manager) continue;
                const { presets, preset_names, settings: current } = manager.getPresetList();
                const name = current[key];
                if (typeof name !== 'string') continue;
                const index = Array.isArray(preset_names) ? preset_names.indexOf(name) : preset_names[name];
                if (index === undefined || index === -1) continue;
                const body = await hydrate(presets[index], presets);
                check();
                pins.set(collectionFor(api), body);
            }
            trim();
        },
        async wait(api) {
            check();
            await active.get(collectionFor(api));
            check();
        },
        track(body, array, api, name) {
            check();
            const existing = bodies.get(body);
            if (existing) {
                existing.arrays.add(array);
                runtime.saved(body);
                return;
            }
            const collection = collectionFor(api);
            const declaration = {
                __tavernSprintPreset: { collection, id: name + '.json' },
                name,
                ...(collection === 'instruct' && Object.hasOwn(body, 'activation_regex')
                    ? { activation_regex: body.activation_regex }
                    : {}),
            };
            const baseline = JSON.stringify(body);
            const entry = { declaration, arrays: new Set([array]), baseline, bytes: baseline.length * 4, users: 0, dirty: false };
            bodies.set(body, entry);
            resident.set(body, entry);
            canonical.set(declaration, body);
            queueMicrotask(trim);
        },
        saved(body) {
            const entry = bodies.get(body);
            if (entry) {
                entry.baseline = JSON.stringify(body);
                entry.bytes = entry.baseline.length * 4;
                entry.dirty = false;
                if (entry.declaration.__tavernSprintPreset.collection === 'instruct') {
                    delete entry.declaration.activation_regex;
                    if (Object.hasOwn(body, 'activation_regex')) entry.declaration.activation_regex = body.activation_regex;
                }
            }
        },
        async barrier() {
            while (true) {
                check();
                const snapshot = [...ready.values()];
                await Promise.all(snapshot);
                check();
                if (snapshot.length === ready.size && snapshot.every((job) => [...ready.values()].includes(job))) return;
            }
        },
        async edit(manager, name, apply) {
            const { presets, preset_names } = manager.getPresetList();
            const index = Array.isArray(preset_names) ? preset_names.indexOf(name) : preset_names[name];
            const body = await hydrate(presets[index], presets),
                entry = bodies.get(body);
            check();
            if (entry) entry.users++;
            try {
                return await apply();
            } finally {
                if (entry) entry.users--;
                trim();
            }
        },
        recordSaved({ apiId, name, preset }) {
            check();
            const collection = collectionFor(apiId);
            for (const [body, entry] of resident) {
                const declaration = entry.declaration.__tavernSprintPreset;
                if (declaration.collection !== collection || declaration.id !== name + '.json') continue;
                // BB saves a snapshot, then Object.assigns it into the native cache. Other dirty fields stay dirty.
                const saved = body === preset ? preset : Object.assign(JSON.parse(entry.baseline), preset);
                entry.baseline = JSON.stringify(saved);
                entry.bytes = entry.baseline.length * 4;
                entry.dirty = false;
                if (collection === 'instruct') {
                    delete entry.declaration.activation_regex;
                    if (Object.hasOwn(saved, 'activation_regex')) entry.declaration.activation_regex = saved.activation_regex;
                }
            }
        },
        async byName(manager, name) {
            const { presets, preset_names } = manager.getPresetList();
            const index = Array.isArray(preset_names) ? preset_names.indexOf(name) : preset_names[name];
            const value = await hydrate(presets[index], presets);
            check();
            // Callers retain the returned body even if the native array is evicted.
            trim();
            return value;
        },
        async findContent(array, content) {
            for (let i = 0; i < array.length; i++) {
                const value = await hydrate(array[i], array);
                check();
                const matches = value.content === content;
                trim();
                if (matches) return value.name;
            }
            return undefined;
        },
        dispose(reason = new DOMException('Preset catalog disposed', 'AbortError')) {
            if (!alive) return;
            alive = false;
            initialization.abort(reason);
            client.dispose();
            for (const controller of controllers.values()) controller.abort(new DOMException('Preset catalog disposed', 'AbortError'));
            resident.clear();
            pins.clear();
            active.clear();
            ready.clear();
            controllers.clear();
            pending.clear();
            bodies = new WeakMap();
            canonical = new WeakMap();
        },
    };
    globalThis.__tavernSprintPresetCatalog = runtime;
    async function prepare(collection) {
        const { items, failed = [] } = await client.list(collection, { signal: initialization.signal });
        check();
        const array = items.map((item) => ({
            __tavernSprintPreset: { collection, id: item.id, revision: item.revision },
            ...(item.metadata.namePresent ? { name: item.name } : {}),
            ...(collection === 'instruct' && Object.hasOwn(item.metadata, 'activation_regex')
                ? { activation_regex: item.metadata.activation_regex }
                : {}),
        }));
        const index = items.findIndex((item) => item.name === selected[collection]);
        const body =
            typeof selected[collection] === 'string' && index !== -1
                ? await hydrate(array[index], array, { signal: initialization.signal })
                : undefined;
        check();
        return { items, failed, array, body };
    }
    function launch(index) {
        if (index >= COLLECTIONS.length) return;
        const job = prepare(COLLECTIONS[index]);
        // Observe failures immediately, even when an earlier collection is still pending.
        job.catch((error) => runtime.dispose(error));
        pending.set(index, job);
    }
    try {
        launch(0);
        launch(1);
        for (let index = 0; index < COLLECTIONS.length; index++) {
            const collection = COLLECTIONS[index];
            const { items, failed, array, body } = await Promise.race([pending.get(index), cancelled]);
            check();
            pending.delete(index);
            if (failed.length)
                globalThis.toastr?.warning(`${collection}：已跳过 ${failed.length} 个无效 JSON 预设，其余预设仍可使用`, '预设目录', {
                    escapeHtml: true,
                });
            if (MODEL_FIELDS[collection]) {
                const [field, names] = MODEL_FIELDS[collection];
                data[field] = array;
                data[names] = items.map((item) => item.name);
            } else data[collection] = array;
            if (body) pins.set(collection, body);
            // Only publication opens the next slot: at most two unconsumed collections.
            launch(index + 2);
        }
        trim();
        return runtime;
    } catch (error) {
        runtime.dispose(error);
        throw error;
    } finally {
        pending.clear();
    }
}
