// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
const COLLECTIONS = new Set(['novelai', 'openai', 'textgen', 'koboldai', 'instruct', 'context', 'sysprompt', 'reasoning', 'quickreplies']);
const MODEL_PRESETS = new Set(['novelai', 'openai', 'textgen', 'koboldai']);
const API = '/api/settings/catalog';
const failure = (message, fields = {}) => Object.assign(new Error(`实体目录：${message}`), fields);
const aborted = () => new DOMException('页面已离开或账号正在切换', 'AbortError');
function pause(signal) {
    return new Promise((resolve, reject) => {
        signal.throwIfAborted();
        const timer = setTimeout(() => {
            signal.removeEventListener('abort', cancel);
            resolve();
        }, 500);
        const cancel = () => {
            clearTimeout(timer);
            reject(signal.reason);
        };
        signal.addEventListener('abort', cancel, { once: true });
    });
}

/** No retained body cache. Concurrent readers get independent mutable payloads. */
export function createEntityClient({
    fetchImpl = globalThis.fetch,
    getHeaders = () => globalThis.SillyTavern.getContext().getRequestHeaders(),
    wait = pause,
    onProgress = () => {},
} = {}) {
    const lifetime = new AbortController(),
        pending = new Map();
    function signalFor(signal) {
        return signal ? AbortSignal.any([signal, lifetime.signal]) : lifetime.signal;
    }
    function route(collection, action) {
        if (!COLLECTIONS.has(collection)) throw failure('未知集合');
        return `${API}/${collection}/${action}`;
    }
    async function read(url, body, signal) {
        signal.throwIfAborted();
        const headers = new Headers(getHeaders());
        const serialized = body === undefined ? undefined : JSON.stringify(body);
        const key = JSON.stringify([url, serialized, [...headers].sort()]);
        let job = pending.get(key);
        if (!job) {
            job = { controller: new AbortController(), consumers: new Set() };
            pending.set(key, job);
            job.promise = Promise.resolve().then(async () => {
                job.controller.signal.throwIfAborted();
                const response = await fetchImpl(url, {
                    method: body === undefined ? 'GET' : 'POST',
                    headers,
                    body: serialized,
                    cache: 'no-store',
                    signal: job.controller.signal,
                });
                let payload;
                try {
                    payload = await response.json();
                } catch (error) {
                    if (response.ok) throw error;
                }
                if (!response.ok) throw failure(`读取失败 (${response.status})`, { status: response.status, code: payload?.code });
                return { status: response.status, payload };
            });
            job.promise.then(
                (value) => finish(null, value),
                (error) => finish(error),
            );
            function finish(error, value) {
                if (pending.get(key) === job) pending.delete(key);
                for (const consumer of job.consumers) {
                    consumer.cleanup();
                    if (error) consumer.reject(error);
                    // The final reader owns the parsed response; earlier readers need
                    // independent mutable copies. Nothing retains a body after delivery.
                    else consumer.resolve(job.consumers.size ? structuredClone(value) : value);
                }
            }
        }
        return new Promise((resolve, reject) => {
            const consumer = {
                resolve,
                reject,
                cleanup: () => {
                    job.consumers.delete(consumer);
                    signal.removeEventListener('abort', cancel);
                },
            };
            const cancel = () => {
                consumer.cleanup();
                reject(signal.reason);
                if (!job.consumers.size) {
                    if (pending.get(key) === job) pending.delete(key);
                    job.controller.abort(signal.reason);
                }
            };
            job.consumers.add(consumer);
            signal.addEventListener('abort', cancel, { once: true });
        });
    }
    return {
        async list(collection, { signal } = {}) {
            const combined = signalFor(signal),
                url = route(collection, 'query');
            let items = [],
                cursor = null,
                generation,
                total,
                failed,
                restarts = 0;
            const ids = new Set(),
                cursors = new Set();
            while (true) {
                combined.throwIfAborted();
                let response;
                try {
                    response = await read(url, { limit: 50, cursor }, combined);
                } catch (error) {
                    if (error.status !== 409 || error.code !== 'ENTITY_CATALOG_CHANGED' || restarts++ >= 1) throw error;
                    items = [];
                    cursor = null;
                    generation = undefined;
                    total = undefined;
                    ids.clear();
                    cursors.clear();
                    continue;
                }
                let payload = response.payload;
                if (response.status === 202) {
                    while (payload?.state !== 'ready') {
                        if (payload?.state !== 'building') throw failure('索引构建失败');
                        onProgress(collection, payload);
                        await wait(combined);
                        combined.throwIfAborted();
                        payload = (await read(route(collection, 'status'), undefined, combined)).payload;
                    }
                    continue;
                }
                if (
                    typeof payload?.generation !== 'string' ||
                    !Number.isSafeInteger(payload.total) ||
                    payload.total < 0 ||
                    !Array.isArray(payload.items) ||
                    (payload.nextCursor !== null && typeof payload.nextCursor !== 'string')
                )
                    throw failure('分页响应结构不兼容');
                if (generation !== undefined && (generation !== payload.generation || total !== payload.total))
                    throw failure('分页快照不一致');
                generation = payload.generation;
                total = payload.total;
                failed = payload.failed;
                for (const item of payload.items) {
                    if (
                        !item ||
                        typeof item.id !== 'string' ||
                        !Object.hasOwn(item, 'name') ||
                        typeof item.revision !== 'string' ||
                        !item.metadata ||
                        typeof item.metadata !== 'object' ||
                        ids.has(item.id)
                    )
                        throw failure('实体声明无效或重复');
                    ids.add(item.id);
                    items.push(item);
                }
                if (items.length > total) throw failure('目录数量不一致');
                if (payload.nextCursor === null) {
                    if (items.length !== total) throw failure('目录未完整返回');
                    combined.throwIfAborted();
                    return { generation, items, failed };
                }
                if (!payload.items.length || cursors.has(payload.nextCursor)) throw failure('分页游标未前进');
                cursor = payload.nextCursor;
                cursors.add(cursor);
            }
        },
        async get(collection, id, { revision, signal } = {}) {
            const combined = signalFor(signal);
            const body = revision === undefined ? { id } : { id, revision };
            const { payload } = await read(route(collection, 'get'), body, combined);
            combined.throwIfAborted();
            if (
                payload?.id !== id ||
                typeof payload.revision !== 'string' ||
                !Object.hasOwn(payload, 'body') ||
                (MODEL_PRESETS.has(collection) && typeof payload.body !== 'string')
            )
                throw failure('实体正文响应不兼容');
            return payload;
        },
        dispose() {
            lifetime.abort(aborted());
            for (const job of pending.values()) job.controller.abort(lifetime.signal.reason);
            pending.clear();
        },
    };
}
