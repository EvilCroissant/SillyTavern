// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
import fs from 'node:fs/promises';
import { constants, watch } from 'node:fs';
import path from 'node:path';
import { createHash, randomUUID } from 'node:crypto';
import { requireTrustedCacheRoot, userIndexStorage } from './index-storage.js';

/** Private collections; native public settings endpoints are not modified. */
export const ENTITY_COLLECTIONS = Object.freeze(
    Object.fromEntries(
        [
            ['novelai', 'novelAI_Settings', true],
            ['openai', 'openAI_Settings', true],
            ['textgen', 'textGen_Settings', true],
            ['koboldai', 'koboldAI_Settings', true],
            ...['instruct', 'context', 'sysprompt', 'reasoning', 'quickreplies'].map((key) => [key, key, false]),
        ].map(([key, directory, raw]) => [key, Object.freeze({ directory, raw })]),
    ),
);
const VERSION = 1;
const INDEX_VERSION = 2;
const PAGE_BYTES = 8 * 1024 * 1024;
const error = (status, code) => Object.assign(new Error(code), { status, code });
const validId = (id) => typeof id === 'string' && path.extname(id) === '.json' && id !== '.json' && !/[\\/\0]/.test(id);
const stamp = (s) => `${s.dev}:${s.ino}:${s.size}:${s.mtimeNs}:${s.ctimeNs}`;
const sidecar = (id) => createHash('sha256').update(id).digest('hex') + '.json';
const object = (value) => value !== null && typeof value === 'object' && !Array.isArray(value);
const property = (value, key, fallback) => (Object.hasOwn(value, key) ? value[key] : fallback);

function qrMetadata(value) {
    if (!object(value) || typeof value.name !== 'string' || !value.name) throw error(422, 'INVALID_QR_SET');
    const legacy = value.version !== 2;
    const entries = legacy ? value.quickReplySlots : value.qrList;
    if (!Array.isArray(entries)) throw error(422, 'INVALID_QR_SET');
    const qrList = entries.map((entry, index) => {
        if (!object(entry)) throw error(422, 'INVALID_QR_SET');
        const contexts = (legacy ? entry.contextMenu : entry.contextList) ?? [];
        if (!Array.isArray(contexts) || contexts.some((item) => !object(item))) throw error(422, 'INVALID_QR_SET');
        const result = {
            id: legacy ? index + 1 : entry.id,
            icon: legacy ? undefined : entry.icon,
            label: legacy ? (entry.label ?? '') : property(entry, 'label', ''),
            showLabel: legacy ? false : property(entry, 'showLabel', false),
            title: legacy ? (entry.title ?? '') : property(entry, 'title', ''),
            preventAutoExecute: legacy ? true : property(entry, 'preventAutoExecute', true),
            isHidden: legacy ? (entry.hidden ?? false) : property(entry, 'isHidden', false),
            automationId: legacy ? (entry.automationId ?? '') : property(entry, 'automationId', ''),
            contextList: contexts.map((item) => ({
                set: legacy ? item.preset : item.set,
                isChained: legacy ? item.chain : item.isChained,
            })),
        };
        for (const [field, old] of [
            ['executeOnStartup', 'appStartup'],
            ['executeOnUser', 'userMessage'],
            ['executeOnAi', 'botMessage'],
            ['executeOnChatChange', 'chatLoad'],
            ['executeOnGroupMemberDraft', 'groupMemberDraft'],
            ['executeOnNewChat', 'newChat'],
            ['executeBeforeGeneration', 'beforeGeneration'],
        ])
            result[field] = legacy ? (entry[`autoExecute_${old}`] ?? false) : property(entry, field, false);
        return result;
    });
    return {
        version: VERSION,
        sourceVersion: value.version ?? null,
        scope: property(value, 'scope', 'global'),
        disableSend: legacy ? (value.quickActionEnabled ?? false) : property(value, 'disableSend', false),
        placeBeforeInput: legacy ? (value.placeBeforeInputEnabled ?? false) : property(value, 'placeBeforeInput', false),
        injectInput: legacy ? (value.AutoInputInject ?? false) : property(value, 'injectInput', false),
        color: property(value, 'color', 'transparent'),
        onlyBorderColor: property(value, 'onlyBorderColor', false),
        idIndex: property(value, 'idIndex', 0),
        qrList,
    };
}

/** Fixed-root, no-symlink file access. Revalidate parents around every operation. */
class PrivateFiles {
    constructor(root, parts, checkOpen = () => {}) {
        this.checkOpen = checkOpen;
        this.root = root;
        this.parts = parts;
        this.directory = path.join(root, ...parts);
    }
    async initialize(create = false) {
        const stat = await fs.lstat(this.root);
        this.identity = `${stat.dev}:${stat.ino}`;
        await this.validate(create);
    }
    async validate(create = false) {
        const root = await fs.lstat(this.root);
        if (!root.isDirectory() || root.isSymbolicLink() || `${root.dev}:${root.ino}` !== this.identity)
            throw error(500, 'UNSAFE_ENTITY_PATH');
        let current = this.root;
        for (const part of this.parts) {
            current = path.join(current, part);
            if (create)
                try {
                    this.checkOpen();
                    await fs.mkdir(current, { mode: 0o700 });
                } catch (cause) {
                    if (cause.code !== 'EEXIST') throw cause;
                }
            const stat = await fs.lstat(current);
            if (!stat.isDirectory() || stat.isSymbolicLink()) throw error(500, 'UNSAFE_ENTITY_PATH');
        }
    }
    async revision(name) {
        await this.validate();
        try {
            const stat = await fs.lstat(path.join(this.directory, name), { bigint: true });
            if (!stat.isFile() || stat.isSymbolicLink()) throw error(403, 'UNSAFE_ENTITY_PATH');
            return stamp(stat);
        } catch (cause) {
            if (cause.code === 'ENOENT') return null;
            throw cause;
        }
    }
    async read(name, signal) {
        await this.validate();
        const handle = await fs.open(path.join(this.directory, name), constants.O_RDONLY | constants.O_NOFOLLOW);
        try {
            await this.validate();
            const before = await handle.stat({ bigint: true });
            if (!before.isFile()) throw error(403, 'UNSAFE_ENTITY_PATH');
            signal?.throwIfAborted();
            const text = await handle.readFile({ encoding: 'utf8', signal });
            await this.validate();
            if (stamp(before) !== stamp(await handle.stat({ bigint: true })) || stamp(before) !== (await this.revision(name)))
                throw error(409, 'ENTITY_CHANGED');
            signal?.throwIfAborted();
            return { text, revision: stamp(before) };
        } finally {
            await handle.close();
        }
    }
    async write(name, text) {
        await this.validate();
        this.checkOpen();
        const temporary = `${name}.${randomUUID()}.tmp`;
        let handle;
        try {
            handle = await fs.open(
                path.join(this.directory, temporary),
                constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY | constants.O_NOFOLLOW,
                0o600,
            );
            await this.validate();
            this.checkOpen();
            await handle.writeFile(text);
            await handle.close();
            handle = null;
            await this.validate();
            this.checkOpen();
            await fs.rename(path.join(this.directory, temporary), path.join(this.directory, name));
        } finally {
            await handle?.close();
            await this.validate();
            await fs.rm(path.join(this.directory, temporary), { force: true });
        }
    }
    async remove(name) {
        await this.validate();
        this.checkOpen();
        await fs.rm(path.join(this.directory, name), { force: true });
    }
}

export class EntityCatalogRegistry {
    constructor({
        cacheRoot,
        qrSaveId,
        projectionRevision,
        schedule,
        concurrency = 2,
        maxQueuedRequests = 32,
        onBodyRead = () => {},
        beforeBodyRead = async () => {},
        watchDirectory = watch,
    } = {}) {
        if (!Number.isInteger(concurrency) || concurrency < 1 || concurrency > 8) throw error(400, 'INVALID_CONCURRENCY');
        if (!Number.isInteger(maxQueuedRequests) || maxQueuedRequests < 0 || maxQueuedRequests > 256)
            throw error(400, 'INVALID_QUEUE_LIMIT');
        this.cacheRoot = requireTrustedCacheRoot(cacheRoot);
        if (qrSaveId !== undefined && (typeof qrSaveId !== 'function' || typeof projectionRevision !== 'string'))
            throw error(500, 'INVALID_ENTITY_PROJECTION');
        this.qrSaveId = qrSaveId;
        this.projectionRevision = projectionRevision ?? 'no-qr-save-projection';
        this.schedule = schedule;
        this.concurrency = concurrency;
        this.maxQueuedRequests = maxQueuedRequests;
        this.onBodyRead = onBodyRead;
        this.beforeBodyRead = beforeBodyRead;
        this.watchDirectory = watchDirectory;
        this.catalogs = new Map();
        this.active = 0;
        this.queue = [];
        this.queuedRequests = 0;
        this.jobs = new Set();
        this.closed = false;
        this.lifetime = new AbortController();
    }
    run(task, { signal, internal = false, directories } = {}) {
        const combined = AbortSignal.any(signal ? [signal, this.lifetime.signal] : [this.lifetime.signal]);
        const job = this.execute(task, combined, internal, directories);
        this.jobs.add(job);
        job.then(
            () => this.jobs.delete(job),
            () => this.jobs.delete(job),
        );
        return job;
    }
    async execute(task, signal, internal, directories) {
        signal.throwIfAborted();
        if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
        if (this.active < this.concurrency) {
            this.active++;
        } else {
            if (!internal && this.queuedRequests >= this.maxQueuedRequests) throw error(429, 'ENTITY_QUEUE_FULL');
            await new Promise((resolve, reject) => {
                const entry = { internal, resolve, reject, cleanup: () => signal.removeEventListener('abort', cancel) };
                const cancel = () => {
                    const index = this.queue.indexOf(entry);
                    if (index < 0) return;
                    this.queue.splice(index, 1);
                    if (!internal) this.queuedRequests--;
                    entry.cleanup();
                    reject(signal.reason);
                };
                this.queue.push(entry);
                if (!internal) this.queuedRequests++;
                signal.addEventListener('abort', cancel, { once: true });
            });
        }
        try {
            signal.throwIfAborted();
            return await (this.schedule ? this.schedule(() => task(signal), { signal, priority: !internal, directories }) : task(signal));
        } finally {
            const next = this.queue.shift();
            if (next) {
                next.cleanup();
                if (!next.internal) this.queuedRequests--;
                next.resolve();
            } else this.active--;
        }
    }
    async forUser(user, collection) {
        if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
        if (typeof collection !== 'string' || !Object.hasOwn(ENTITY_COLLECTIONS, collection)) throw error(400, 'INVALID_COLLECTION');
        const spec = ENTITY_COLLECTIONS[collection];
        const suppliedRoot = path.resolve(user.directories.root),
            root = await fs.realpath(suppliedRoot);
        const relative = path.relative(suppliedRoot, path.resolve(user.directories[spec.directory]));
        const directory = path.join(root, relative);
        if (!relative || relative === '..' || relative.startsWith(`..${path.sep}`) || path.isAbsolute(relative))
            throw error(403, 'UNSAFE_ENTITY_PATH');
        if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
        const storage = userIndexStorage(this.cacheRoot, root);
        const key = JSON.stringify([root, collection]);
        if (!this.catalogs.has(key)) this.catalogs.set(key, new EntityCatalog(this, root, relative.split(path.sep), collection, storage));
        const catalog = this.catalogs.get(key);
        if (catalog.source.directory !== directory) throw error(403, 'ENTITY_DIRECTORY_CHANGED');
        return catalog;
    }
    async dispose() {
        this.closed = true;
        this.lifetime.abort(error(503, 'ENTITY_CATALOG_CLOSED'));
        await Promise.all([...this.catalogs.values()].map((catalog) => catalog.dispose()));
        await Promise.allSettled([...this.jobs]);
    }
}

class EntityCatalog {
    constructor(registry, root, sourceParts, collection, storage) {
        this.registry = registry;
        this.collection = collection;
        this.projectionRevision = collection === 'quickreplies' ? registry.projectionRevision : 'preset-v1';
        this.spec = ENTITY_COLLECTIONS[collection];
        this.source = new PrivateFiles(root, sourceParts);
        this.cache = new PrivateFiles(storage.root, [storage.key, collection], () => this.ensureOpen());
        this.rows = new Map();
        this.generation = randomUUID();
        this.state = 'idle';
        this.progress = { done: 0, total: 0, failed: 0 };
        this.metrics = { bodyReads: 0, bodyBytes: 0 };
        this.lastBuild = null;
        this.initializing = null;
        this.loaded = false;
        this.job = null;
        this.refreshing = null;
        this.changed = new Set();
        this.dirty = true;
        this.watchFailed = false;
        this.snapshots = new Map();
        this.closed = false;
        this.failure = null;
        this.requests = new Set();
    }
    ensureOpen() {
        if (this.closed || this.registry.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
    }
    request(task) {
        const request = Promise.resolve().then(async () => {
            this.ensureOpen();
            const result = await task();
            this.ensureOpen();
            return result;
        });
        this.requests.add(request);
        request.then(
            () => this.requests.delete(request),
            () => this.requests.delete(request),
        );
        return request;
    }
    status() {
        return this.request(() => this.readStatus());
    }
    query(input) {
        return this.request(() => this.readQuery(input));
    }
    get(input, options) {
        return this.request(() => this.readEntity(input, options));
    }
    revision(input) {
        return this.request(() => this.readRevision(input));
    }
    async initialize() {
        if (this.loaded) return;
        if (this.initializing) return this.initializing;
        this.initializing = (async () => {
            await this.source.initialize();
            await this.cache.initialize(true);
            try {
                const data = JSON.parse((await this.cache.read('manifest.json')).text);
                if (
                    data.version === INDEX_VERSION &&
                    data.projectionRevision === this.projectionRevision &&
                    data.collection === this.collection &&
                    Array.isArray(data.records) &&
                    typeof data.generation === 'string'
                ) {
                    for (const row of data.records)
                        if (validId(row.id) && typeof row.revision === 'string' && ['ready', 'invalid'].includes(row.status))
                            this.rows.set(row.id, row);
                    this.generation = data.generation;
                    this.lastBuild = data.lastBuild ?? null;
                }
            } catch (cause) {
                if (cause.code !== 'ENOENT' && !(cause instanceof SyntaxError)) throw cause;
            }
            this.ensureOpen();
            try {
                this.watcher = this.registry.watchDirectory(this.source.directory, { persistent: false }, (_event, name) => {
                    if (name && validId(String(name))) this.changed.add(String(name));
                    else this.dirty = true;
                });
                this.watcher.on('error', () => {
                    this.watchFailed = true;
                    this.dirty = true;
                    this.watcher.close();
                });
                this.watcher.on('close', () => {
                    if (!this.closed) {
                        this.watchFailed = true;
                        this.dirty = true;
                    }
                });
            } catch {
                this.watchFailed = true;
            }
            this.loaded = true;
        })();
        try {
            await this.initializing;
        } finally {
            this.initializing = null;
        }
    }
    async persist() {
        this.ensureOpen();
        this.generation = randomUUID();
        this.snapshots.clear();
        await this.cache.write(
            'manifest.json',
            JSON.stringify({
                version: INDEX_VERSION,
                projectionRevision: this.projectionRevision,
                collection: this.collection,
                generation: this.generation,
                lastBuild: this.lastBuild,
                records: [...this.rows.values()],
            }),
        );
    }
    async refresh(full = true, retry = false) {
        if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
        await this.initialize();
        this.ensureOpen();
        await this.cache.validate();
        this.ensureOpen();
        await this.source.validate();
        this.ensureOpen();
        if (this.job) return;
        if (this.state === 'error' && !retry) return;
        if (this.refreshing) {
            await this.refreshing;
            if (full && !this.job) return this.refresh(true, retry);
            return;
        }
        this.refreshing = this.reconcile(full);
        try {
            await this.refreshing;
        } finally {
            this.refreshing = null;
        }
    }
    async reconcile(full) {
        const directoryRevision = stamp(await fs.stat(this.source.directory, { bigint: true }));
        full = full || this.dirty || this.watchFailed || directoryRevision !== this.directoryRevision;
        const ids = full ? (await fs.readdir(this.source.directory)).filter(validId) : [...this.changed];
        this.changed.clear();
        this.dirty = false;
        this.directoryRevision = directoryRevision;
        const inventory = new Map(),
            pending = [];
        for (const id of ids) {
            const revision = await this.source.revision(id);
            if (revision) inventory.set(id, revision);
            if (revision && this.rows.get(id)?.revision !== revision) pending.push({ id, revision });
        }
        const removed = full
            ? [...this.rows.keys()].filter((id) => !inventory.has(id))
            : ids.filter((id) => !inventory.has(id) && this.rows.has(id));
        this.ensureOpen();
        for (const id of removed) {
            this.ensureOpen();
            await this.cache.remove(sidecar(id));
            this.rows.delete(id);
        }
        for (const item of pending) this.rows.delete(item.id);
        this.progress = {
            done: this.rows.size,
            total: this.rows.size + pending.length,
            failed: [...this.rows.values()].filter((row) => row.status === 'invalid').length,
        };
        this.failure = null;
        if (pending.length) {
            this.state = 'building';
            this.snapshots.clear();
            this.job = this.build(pending)
                .catch((cause) => {
                    this.state = 'error';
                    this.failure = { code: cause.code ?? cause.name, message: cause.message };
                })
                .finally(() => {
                    this.job = null;
                });
        } else {
            if (removed.length || this.state === 'idle') await this.persist();
            this.state = 'ready';
        }
    }
    async readBody(id, options = {}, project = (result) => result) {
        return this.registry.run(
            async (signal) => {
                if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
                await this.registry.beforeBodyRead({ collection: this.collection, id, signal });
                signal.throwIfAborted();
                const result = await this.source.read(id, signal);
                this.metrics.bodyReads++;
                this.metrics.bodyBytes += Buffer.byteLength(result.text);
                this.registry.onBodyRead({ collection: this.collection, id, bytes: Buffer.byteLength(result.text) });
                return project(result);
            },
            { ...options, directories: { root: this.source.root } },
        );
    }
    async build(pending) {
        const started = performance.now(),
            before = { ...this.metrics };
        for (const { id, revision } of pending) {
            if (this.closed) return;
            let descriptor, invalid;
            try {
                descriptor = await this.readBody(id, { internal: true }, (result) => {
                    if (result.revision !== revision) return null;
                    const value = JSON.parse(result.text);
                    const descriptor = {
                        id,
                        name: this.spec.raw ? id.slice(0, -5) : (value?.name ?? null),
                        revision,
                        metadata:
                            this.collection === 'quickreplies'
                                ? qrMetadata(value)
                                : {
                                    version: VERSION,
                                    namePresent: this.spec.raw || Object.hasOwn(Object(value), 'name'),
                                    bodyKind: this.spec.raw ? 'json-string' : 'json-value',
                                },
                    };
                    if (this.collection === 'quickreplies' && this.registry.qrSaveId)
                        descriptor.metadata.nativeSaveId = this.registry.qrSaveId(value?.name);
                    if (this.collection === 'instruct' && Object.hasOwn(Object(value), 'activation_regex'))
                        descriptor.metadata.activation_regex = value.activation_regex;
                    return descriptor;
                });
                if (!descriptor) continue;
            } catch (cause) {
                if (cause instanceof SyntaxError) invalid = 'INVALID_JSON';
                else if (cause.code === 'INVALID_QR_SET') invalid = cause.code;
                else if (cause.code === 'ENOENT' || cause.code === 'ENTITY_CHANGED') continue;
                else throw cause;
            }
            if ((await this.source.revision(id)) !== revision) continue;
            if (invalid) {
                this.rows.set(id, { id, revision, status: 'invalid', code: invalid });
                await this.cache.remove(sidecar(id));
                this.progress.failed++;
            } else {
                const text = JSON.stringify(descriptor);
                await this.cache.write(sidecar(id), text);
                this.rows.set(id, { id, revision, status: 'ready', bytes: Buffer.byteLength(text) });
            }
            this.progress.done = this.rows.size;
        }
        this.lastBuild = {
            durationMs: performance.now() - started,
            bodyReads: this.metrics.bodyReads - before.bodyReads,
            bodyBytes: this.metrics.bodyBytes - before.bodyBytes,
        };
        await this.persist();
        this.state = 'ready';
    }
    async waitForIdle() {
        await this.refreshing;
        await this.job;
    }
    statusBody() {
        return {
            state: this.state,
            generation: this.generation,
            progress: { ...this.progress },
            error: this.failure,
            metrics: { ...this.metrics },
            lastBuild: this.lastBuild,
            invalidationMode: this.watchFailed ? 'full-scan' : 'watch-hints',
        };
    }
    async readStatus() {
        await this.refresh(false);
        return this.statusBody();
    }
    async readQuery({ limit = 50, cursor = null } = {}) {
        if (!Number.isInteger(limit) || limit < 1 || limit > 100 || (cursor !== null && typeof cursor !== 'string'))
            throw error(400, 'INVALID_QUERY');
        let token;
        if (cursor) {
            try {
                token = JSON.parse(Buffer.from(cursor, 'base64url').toString('utf8'));
            } catch {
                throw error(400, 'INVALID_CURSOR');
            }
            if (token.limit !== limit || !Number.isSafeInteger(token.offset) || token.offset < 0) throw error(400, 'INVALID_CURSOR');
        }
        await this.refresh(!cursor, true);
        if (token && (token.generation !== this.generation || this.state !== 'ready')) throw error(409, 'ENTITY_CATALOG_CHANGED');
        if (this.state === 'building') return { status: 202, body: this.statusBody() };
        if (this.state === 'error') return { status: 500, body: this.statusBody() };
        let rows;
        if (token) {
            rows = this.snapshots.get(token.snapshot);
            if (!rows) throw error(409, 'ENTITY_CATALOG_CHANGED');
        } else {
            rows = [...this.rows.values()]
                .filter((row) => row.status === 'ready')
                .sort((a, b) => (this.spec.raw ? a.id.localeCompare(b.id) : a.id < b.id ? -1 : a.id > b.id ? 1 : 0));
            token = { generation: this.generation, snapshot: randomUUID(), offset: 0, limit };
            this.snapshots.set(token.snapshot, rows);
            if (this.snapshots.size > 32) this.snapshots.delete(this.snapshots.keys().next().value);
        }
        const items = [];
        let bytes = 0,
            offset = token.offset;
        while (offset < rows.length && items.length < limit) {
            const row = rows[offset];
            if (items.length && bytes + row.bytes > PAGE_BYTES) break;
            if ((await this.source.revision(row.id)) !== row.revision) throw error(409, 'ENTITY_CATALOG_CHANGED');
            const descriptor = JSON.parse((await this.cache.read(sidecar(row.id))).text);
            if (descriptor.revision !== row.revision || descriptor.id !== row.id || (await this.source.revision(row.id)) !== row.revision)
                throw error(409, 'ENTITY_CATALOG_CHANGED');
            items.push(descriptor);
            bytes += row.bytes;
            offset++;
        }
        return {
            status: 200,
            body: {
                generation: this.generation,
                total: rows.length,
                items,
                nextCursor: offset < rows.length ? Buffer.from(JSON.stringify({ ...token, offset })).toString('base64url') : null,
                failed: [...this.rows.values()].filter((row) => row.status === 'invalid').map(({ id, code }) => ({ id, code })),
            },
        };
    }
    async readRevision({ id, revision } = {}) {
        if (!validId(id) || (revision !== undefined && typeof revision !== 'string')) throw error(400, 'INVALID_ENTITY_ID');
        await this.initialize();
        const current = await this.source.revision(id);
        if (!current) throw error(404, 'ENTITY_NOT_FOUND');
        if (revision !== undefined && current !== revision) throw error(409, 'ENTITY_CHANGED');
        return { id, revision: current };
    }
    async readEntity({ id, revision } = {}, { signal } = {}) {
        signal?.throwIfAborted();
        if (!validId(id) || (revision !== undefined && typeof revision !== 'string')) throw error(400, 'INVALID_ENTITY_ID');
        if (this.closed) throw error(503, 'ENTITY_CATALOG_CLOSED');
        await this.initialize();
        await this.cache.validate();
        const before = await this.source.revision(id);
        if (!before) throw error(404, 'ENTITY_NOT_FOUND');
        if (revision !== undefined && before !== revision) throw error(409, 'ENTITY_CHANGED');
        return this.readBody(id, { signal }, (result) => {
            signal?.throwIfAborted();
            if (result.revision !== before) throw error(409, 'ENTITY_CHANGED');
            let value;
            try {
                value = JSON.parse(result.text);
            } catch {
                throw error(422, 'INVALID_JSON');
            }
            return { id, revision: result.revision, body: this.spec.raw ? result.text : value };
        });
    }
    async dispose() {
        this.closed = true;
        this.watcher?.close();
        await Promise.allSettled([...this.requests]);
        await Promise.allSettled([this.initializing, this.refreshing, this.job]);
        this.watcher?.close();
    }
}
