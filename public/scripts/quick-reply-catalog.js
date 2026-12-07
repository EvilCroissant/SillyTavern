// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
import { createEntityClient } from './entity-catalog.js';

const KEY = '__tavernSprintQuickReplies';
const unloaded = () => {
    throw new Error('Quick Reply body not loaded; use await quickReplyApi.loadSet(name) or withSet().');
};
const fields = ['disableSend', 'placeBeforeInput', 'injectInput', 'color', 'onlyBorderColor', 'idIndex', 'scope'];
const fail = (message) => new Error(`快速回复：${message}`);

/** Native's legacy migration, applied only after the original JSON has been read. */
export function migrateQuickReplySet(value) {
    const body = structuredClone(value);
    if (body.version === 2) return body;
    body.version = 2;
    body.disableSend = body.quickActionEnabled ?? false;
    body.placeBeforeInput = body.placeBeforeInputEnabled ?? false;
    body.injectInput = body.AutoInputInject ?? false;
    body.qrList = body.quickReplySlots.map((slot, index) => {
        const qr = {
            id: index + 1,
            label: slot.label ?? '',
            title: slot.title ?? '',
            message: slot.mes ?? '',
            isHidden: slot.hidden ?? false,
            automationId: slot.automationId ?? '',
            contextList: (slot.contextMenu ?? []).map((link) => ({ set: link.preset, isChained: link.chain })),
        };
        for (const [key, old] of [
            ['Startup', 'appStartup'],
            ['User', 'userMessage'],
            ['Ai', 'botMessage'],
            ['ChatChange', 'chatLoad'],
            ['GroupMemberDraft', 'groupMemberDraft'],
            ['NewChat', 'newChat'],
            ['BeforeGeneration', 'beforeGeneration'],
        ])
            qr[`execute${key === 'BeforeGeneration' ? '' : 'On'}${key}`] = slot[`autoExecute_${old}`] ?? false;
        return qr;
    });
    return body;
}

/** Opt-in native QR registry: metadata identities stay resident; idle bodies do not. */
export async function activateQuickReplyCatalog({
    client,
    QuickReplySet,
    QuickReply,
    QuickReplyApi,
    SettingsUi,
    SlashCommandHandler,
    SlashCommandAbortController,
    globals = globalThis,
    getHeaders = () => ({}),
    maxBodyBytes = 8 * 1024 * 1024,
    maxLoadedSets = 4,
    onError = (error) => globals.toastr?.error(error.message, 'TavernSprint'),
    signal,
    pendingLifecycle,
} = {}) {
    if (globals[KEY] && globals[KEY] !== pendingLifecycle) {
        globals[KEY].check();
        throw fail('已启动，请刷新后重试');
    }
    const controller = new AbortController();
    let closed = false,
        clock = 0;
    const check = () => {
        if (closed || signal?.aborted)
            throw new DOMException('Quick Reply catalog disposed; refresh before using another account', 'AbortError');
    };
    const pending = {
        check,
        dispose() {
            closed = true;
            controller.abort();
        },
    };
    globals[KEY] = pending;
    let directory;
    try {
        directory = await client.list('quickreplies', {
            signal: signal ? AbortSignal.any([signal, controller.signal]) : controller.signal,
        });
    } catch (error) {
        if (globals[KEY] === pending && pendingLifecycle && !closed) globals[KEY] = pendingLifecycle;
        throw error;
    }
    check();
    if (!Array.isArray(directory.failed)) throw fail('目录失败列表格式不兼容');
    if (directory.failed.length)
        onError(
            Object.assign(fail(`已跳过 ${directory.failed.length} 个无效集合；其余快速回复仍可使用`), {
                failed: structuredClone(directory.failed),
            }),
        );
    const states = new Map(),
        owners = new WeakMap(),
        measurements = new WeakMap(),
        cleanup = [],
        selection = new Map(),
        menus = new Set(),
        hovers = new Map(),
        executions = new Map(),
        colorBindings = new WeakMap(),
        colorChanges = new WeakMap();
    function stateOf(set) {
        return states.get(set);
    }
    function bodyBytes(qr) {
        const message = qr.message;
        let measured = measurements.get(qr);
        // Compare the current value so native edits and direct plugin assignments both invalidate it.
        if (!measured || measured.message !== message) {
            measured = { message, bytes: new TextEncoder().encode(message).length };
            measurements.set(qr, measured);
        }
        return measured.bytes;
    }
    function owner(qr) {
        return owners.get(qr) ?? QuickReplySet.list.find((set) => set.qrList.includes(qr));
    }
    function preview(qr) {
        return qr.title || (stateOf(owner(qr))?.loaded === false ? '正文按需加载（悬停读取）' : qr.message);
    }
    function markUnloaded(qr) {
        // Directory identities remain alive; their measurements must not retain evicted bodies.
        measurements.delete(qr);
        Object.defineProperty(qr, 'message', { configurable: true, enumerable: true, get: unloaded, set: unloaded });
        Object.defineProperty(qr, 'tavernSprintBodyState', { configurable: true, value: 'unloaded' });
        if (qr.dom) qr.dom.title = qr.title || '正文按需加载（悬停读取）';
    }
    function clearDom(qr) {
        // Native caches detached editor nodes (including textarea contents) on each QR.
        for (const key of Object.keys(qr)) {
            const value = qr[key];
            if (
                value &&
                typeof value === 'object' &&
                typeof value.nodeType === 'number' &&
                !value.isConnected &&
                !['dom', 'domIcon', 'domLabel'].includes(key)
            )
                qr[key] = null;
        }
        if (qr.editorPopup && !qr.editorPopup.dlg?.isConnected && !qr.editorPopup.dom?.isConnected) qr.editorPopup = null;
        qr.editorExecutePromise = null;
        qr.debugController = null;
        qr.abortController = null;
    }
    function evict() {
        const loaded = [...states.values()].filter((s) => s.loaded);
        for (const state of loaded) state.bytes = state.set.qrList.reduce((n, qr) => n + bodyBytes(qr), 0);
        let size = loaded.reduce((n, s) => n + s.bytes, 0),
            count = loaded.length;
        for (const state of loaded.sort((a, b) => a.used - b.used)) {
            if (size <= maxBodyBytes && count <= maxLoadedSets) break;
            if (state.pins || state.dirty || state.loading) continue;
            state.set.settingsDom?.remove();
            state.set.settingsDom = null;
            for (const qr of state.set.qrList) {
                clearDom(qr);
                markUnloaded(qr);
            }
            size -= state.bytes;
            count--;
            state.bytes = 0;
            state.loaded = false;
        }
    }
    function pin(set) {
        const state = stateOf(set);
        if (!state) return () => {};
        state.pins++;
        let done = false;
        return () => {
            if (done) return;
            done = true;
            state.pins--;
            state.used = ++clock;
            if (state.deleted && !state.pins) {
                for (const qr of set.qrList) {
                    clearDom(qr);
                    markUnloaded(qr);
                }
                states.delete(set);
            }
            evict();
        };
    }
    async function hydrate(set) {
        check();
        const state = stateOf(set);
        if (!state || state.loaded) return set;
        if (!state.loading)
            state.loading = (async () => {
                const response = await client.get('quickreplies', state.id, { revision: state.revision, signal: controller.signal });
                check();
                if (set.isDeleted) throw fail('集合已删除');
                const body = migrateQuickReplySet(response.body);
                if (body.name !== set.name || !Array.isArray(body.qrList)) throw fail('集合正文与目录不一致，请刷新');
                // Stage every entry before touching live identities. Native permits duplicate IDs;
                // match their occurrences in order rather than collapsing them into one object.
                const staged = body.qrList.map((props) => {
                    const fresh = QuickReply.from(props);
                    if (typeof fresh.message !== 'string') throw fail('快速回复 message 必须是文本');
                    return { fresh, data: QuickReply.prototype.toJSON.call(fresh) };
                });
                const existing = new Map();
                for (const qr of set.qrList) {
                    if (!existing.has(qr.id)) existing.set(qr.id, []);
                    existing.get(qr.id).push(qr);
                }
                const entries = staged.map(({ fresh, data }) => {
                    const qr = existing.get(fresh.id)?.shift() ?? fresh;
                    Object.defineProperty(qr, 'message', { configurable: true, enumerable: true, writable: true, value: fresh.message });
                    Object.assign(qr, data);
                    Object.defineProperty(qr, 'tavernSprintBodyState', { configurable: true, value: 'loaded' });
                    owners.set(qr, set);
                    return qr;
                });
                for (const key of fields) if (key !== 'scope' && Object.hasOwn(body, key)) set[key] = body[key];
                set.qrList = entries;
                state.loaded = true;
                state.revision = response.revision;
                state.bytes = entries.reduce((n, qr) => n + bodyBytes(qr), 0);
                state.used = ++clock;
                set.init();
                return set;
            })().finally(() => {
                state.loading = null;
                evict();
            });
        return state.loading;
    }
    async function withSet(set, action) {
        check();
        if (!set) return action(set);
        const release = pin(set);
        try {
            await hydrate(set);
            check();
            return await action(set);
        } finally {
            release();
        }
    }
    function withQr(qr, action) {
        return withSet(owner(qr), () => action(qr));
    }
    function wrap(prototype, name, wrapper) {
        if (!prototype || typeof prototype[name] !== 'function') return;
        const original = prototype[name],
            replacement = wrapper(original);
        prototype[name] = replacement;
    }
    function register(set, item) {
        const state = {
            set,
            id: item.id,
            revision: item.revision,
            saveName: item.name,
            saveId: item.metadata?.nativeSaveId,
            loaded: false,
            loading: null,
            bytes: 0,
            pins: 0,
            dirty: false,
            change: 0,
            used: ++clock,
            saving: null,
            pending: null,
        };
        states.set(set, state);
        const save = set.save;
        set.save = function (...args) {
            check();
            if (!state.loaded) throw fail('集合尚未加载，不能保存');
            state.dirty = true;
            state.change++;
            const result = save.apply(this, args);
            result?.catch(onError);
            return result;
        };
    }
    const sets = directory.items.map((item) => {
        if (typeof item.metadata.nativeSaveId !== 'string') throw fail('缺少原生保存文件身份，请重新准备服务端适配');
        const props = { version: 2, name: item.name };
        for (const key of fields) if (Object.hasOwn(item.metadata, key)) props[key] = item.metadata[key];
        const set = QuickReplySet.from(props);
        register(set, item);
        return set;
    });
    const previous = QuickReplySet.list;
    QuickReplySet.list = sets;
    try {
        sets.forEach((set, index) => {
            set.qrList = directory.items[index].metadata.qrList.map((props) => {
                const qr = QuickReply.from(structuredClone(props));
                owners.set(qr, set);
                markUnloaded(qr);
                return qr;
            });
            set.init();
        });
    } catch (error) {
        QuickReplySet.list = previous;
        throw error;
    }

    function trackLoaded(set) {
        if (stateOf(set)) return stateOf(set);
        register(set, { id: `${set.name}.json`, revision: undefined });
        const state = stateOf(set);
        state.loaded = true;
        state.dirty = true;
        state.bytes = set.qrList.reduce((n, qr) => n + bodyBytes(qr), 0);
        for (const qr of set.qrList) owners.set(qr, set);
        return state;
    }
    wrap(
        QuickReplySet.prototype,
        'init',
        (original) =>
            function (...args) {
                trackLoaded(this);
                return original.apply(this, args);
            },
    );
    wrap(
        QuickReplySet.prototype,
        'hookQuickReply',
        (original) =>
            function (qr) {
                owners.set(qr, this);
                return original.call(this, qr);
            },
    );
    wrap(
        QuickReplySet.prototype,
        'addQuickReply',
        (original) =>
            function (...args) {
                trackLoaded(this);
                return original.apply(this, args);
            },
    );
    for (const name of ['execute', 'showEditor'])
        wrap(
            QuickReply.prototype,
            name,
            (original) =>
                function (...args) {
                    return withQr(this, () => original.apply(this, args));
                },
        );
    for (const name of ['debug'])
        wrap(
            QuickReplySet.prototype,
            name,
            (original) =>
                function (...args) {
                    return withSet(this, () => original.apply(this, args));
                },
        );
    wrap(
        QuickReplySet.prototype,
        'executeWithOptions',
        (original) =>
            function (qr, options = {}) {
                return withSet(this, async () => {
                    const executionOptions = { ...options.executionOptions };
                    const abort = options.isEditor
                        ? qr.abortController
                        : (executionOptions.abortController ?? new SlashCommandAbortController());
                    executionOptions.abortController = abort;
                    executions.set(abort, (executions.get(abort) ?? 0) + 1);
                    try {
                        const result = await original.call(this, qr, { ...options, executionOptions });
                        check();
                        return result;
                    } finally {
                        const remaining = executions.get(abort) - 1;
                        if (remaining) executions.set(abort, remaining);
                        else executions.delete(abort);
                    }
                });
            },
    );
    wrap(
        QuickReplySet.prototype,
        'delete',
        (original) =>
            function (...args) {
                return withSet(this, async () => {
                    const state = stateOf(this);
                    if (state?.dirty) await this.save();
                    check();
                    const result = await original.apply(this, args);
                    if (this.isDeleted && state) {
                        state.dirty = false;
                        state.deleted = true;
                    }
                    return result;
                });
            },
    );
    async function performSnapshot(state, job) {
        check();
        const response = await globals.fetch('/api/quick-replies/save', {
            method: 'POST',
            headers: getHeaders(),
            body: job.body,
            signal: controller.signal,
        });
        check();
        if (!response.ok) throw fail(`保存失败 (${response.status})；修改仍保留`);
        let id = state.saveName === job.name ? state.saveId : undefined;
        if (id === undefined) {
            const current = await client.list('quickreplies', { signal: controller.signal });
            check();
            id = current.items.find((item) => item.name === job.name)?.metadata.nativeSaveId;
        }
        if (typeof id !== 'string' || !id.endsWith('.json') || !id || /[\\/\0]/.test(id))
            throw fail('正文已写入，但原生目录无法重新列出此名称；请缩短或更改集合名称后再次保存');
        if (state.change === job.version) {
            state.dirty = false;
            state.id = id;
            state.revision = undefined;
            state.saveName = job.name;
            state.saveId = id;
        }
        state.set.rerender();
    }
    function runSave(state, job) {
        state.saving = job;
        void (async () => {
            let error;
            try {
                await performSnapshot(state, job);
            } catch (cause) {
                error = cause;
            }
            job.body = null;
            state.saving = null;
            const next = state.pending;
            state.pending = null;
            if (next) runSave(state, next);
            evict();
            if (error) job.reject(error);
            else job.resolve();
        })();
    }
    // Preserve native debounce semantics with one active and one latest pending snapshot.
    // A slow connection cannot retain an unbounded queue of complete QR bodies.
    wrap(
        QuickReplySet.prototype,
        'performSave',
        () =>
            async function () {
                check();
                const state = trackLoaded(this);
                const snapshot = { version: state.change, body: JSON.stringify(this), name: this.name };
                if (state.pending) {
                    Object.assign(state.pending, snapshot);
                    return state.pending.promise;
                }
                const job = { ...snapshot };
                job.promise = new Promise((resolve, reject) => {
                    job.resolve = resolve;
                    job.reject = reject;
                });
                if (state.saving) state.pending = job;
                else runSave(state, job);
                return job.promise;
            },
    );
    wrap(
        QuickReply.prototype,
        'unrender',
        (original) =>
            function (...args) {
                hovers.get(this.dom)?.();
                hovers.delete(this.dom);
                return original.apply(this, args);
            },
    );
    wrap(
        QuickReply.prototype,
        'render',
        (original) =>
            function (...args) {
                const dom = original.apply(this, args);
                dom?.addEventListener('mouseenter', () => {
                    if (this.title || hovers.has(dom)) return;
                    const release = pin(owner(this));
                    hovers.set(dom, release);
                    hydrate(owner(this))
                        .then(() => {
                            check();
                            if (hovers.has(dom) && this.dom) this.dom.title = this.message;
                        })
                        .catch((error) => {
                            release();
                            hovers.delete(dom);
                            if (!closed) onError(error);
                        });
                });
                dom?.addEventListener('mouseleave', () => {
                    hovers.get(dom)?.();
                    hovers.delete(dom);
                });
                return dom;
            },
    );
    const mutations = [
        'createQuickReply',
        'updateQuickReply',
        'deleteQuickReply',
        'createContextItem',
        'deleteContextItem',
        'clearContextMenu',
        'updateSet',
    ];
    for (const name of mutations)
        wrap(
            QuickReplyApi?.prototype,
            name,
            (original) =>
                function (setName, ...args) {
                    check();
                    const set = this.getSetByName(setName),
                        state = stateOf(set);
                    if (!state || state.loaded) return original.call(this, setName, ...args);
                    return withSet(set, async () => {
                        const value = await original.call(this, setName, ...args);
                        await set.save();
                        return value;
                    });
                },
        );
    // Explicit async public entry points for opt-in plugin adapters; synchronous getters remain descriptors.
    if (QuickReplyApi) {
        const proto = QuickReplyApi.prototype;
        for (const [name, fn] of Object.entries({
            loadSet(name) {
                return withSet(this.getSetByName(name), (set) => JSON.parse(JSON.stringify(set)));
            },
            withSet(name, action) {
                return withSet(this.getSetByName(name), action);
            },
        })) {
            Object.defineProperty(proto, name, { configurable: true, value: fn });
        }
    }
    for (const name of [...mutations.filter((x) => x !== 'updateSet'), 'getQuickReply'])
        wrap(
            SlashCommandHandler?.prototype,
            name,
            (original) =>
                function (args, ...rest) {
                    const set = QuickReplySet.get(args.set);
                    return withSet(set, async () => {
                        const value = await original.call(this, args, ...rest);
                        if (name !== 'getQuickReply' && stateOf(set)?.dirty) await set.save();
                        return value;
                    });
                },
        );
    if (SettingsUi) {
        wrap(
            SettingsUi.prototype,
            'onQrSetChange',
            (original) =>
                function (...args) {
                    return selectEditor(this, original, args);
                },
        );
        for (const name of ['exportQrSet', 'duplicateQrSet', 'renameQrSet', 'deleteQrSet', 'onQrListSort'])
            wrap(
                SettingsUi.prototype,
                name,
                (original) =>
                    function (...args) {
                        return withSet(this.currentQrSet, () => original.apply(this, args));
                    },
            );
        wrap(
            SettingsUi.prototype,
            'unrender',
            (original) =>
                function (...args) {
                    const current = selection.get(this);
                    current?.release?.();
                    selection.delete(this);
                    return original.apply(this, args);
                },
        );
    }
    function syncColor(ui, value) {
        const control = ui.color;
        if (!control) return;
        let binding = colorBindings.get(control);
        if (!binding) {
            binding = { syncing: 0, normalized: undefined };
            colorBindings.set(control, binding);
        }
        binding.syncing++;
        try {
            // The component resets from its color attribute in connectedCallback, including reconnects.
            // Keep that attribute authoritative; its synchronous change events are display updates only.
            control.setAttribute('color', value ?? 'transparent');
            binding.normalized = control.rgb;
        } finally {
            binding.syncing--;
        }
    }
    function requestColor(ui, value) {
        const set = ui.currentQrSet;
        if (!set || closed) return Promise.resolve(false);
        const token = {};
        colorChanges.set(set, token);
        return withSet(set, async () => {
            if (colorChanges.get(set) !== token) return false;
            set.color = value;
            if (ui.currentQrSet === set) syncColor(ui, value);
            set.updateColor();
            await set.save();
            return true;
        }).catch((error) => {
            if (!closed) {
                if (ui.currentQrSet === set && colorChanges.get(set) === token) syncColor(ui, set.color);
                onError(error);
            }
            return false;
        });
    }
    function changeColor(ui, value) {
        if (closed || !ui.dom?.closest('body') || typeof value !== 'string') return Promise.resolve(false);
        const binding = colorBindings.get(ui.color);
        if (!binding || binding.syncing) return Promise.resolve(false);
        // A late custom-element upgrade emits its first normalized value on connection.
        if (binding.normalized === undefined) {
            binding.normalized = value;
            return Promise.resolve(false);
        }
        if (binding.normalized === value) return Promise.resolve(false);
        binding.normalized = value;
        return requestColor(ui, value);
    }
    function clearColor(ui) {
        if (closed || !ui.currentQrSet) return Promise.resolve(false);
        const previous = colorBindings.get(ui.color)?.normalized;
        syncColor(ui, 'transparent');
        const value = colorBindings.get(ui.color)?.normalized ?? 'transparent';
        return previous === value ? Promise.resolve(false) : requestColor(ui, value);
    }
    function busy(ui, value) {
        for (const node of ui.dom?.querySelectorAll(
            '#qr--set-settings, #qr--set-qrList, .qr--set-qrListActions, #qr--set-rename, #qr--set-export, #qr--set-duplicate, #qr--set-delete',
        ) ?? [])
            node.inert = value;
        ui.qrList?.setAttribute('aria-busy', String(value));
    }
    async function selectEditor(ui, original, args) {
        const old = selection.get(ui);
        old?.release?.();
        const token = { listener: old?.listener };
        selection.set(ui, token);
        busy(ui, true);
        if (ui.qrList) ui.qrList.textContent = '正在加载快速回复正文…';
        if (!ui.dom?.isConnected) {
            ui.currentQrSet = QuickReplySet.get(ui.currentSet.value);
            syncColor(ui, ui.currentQrSet?.color ?? 'transparent');
            if (ui.qrList) ui.qrList.textContent = '打开此面板时加载快速回复正文。';
            if (!old?.listener) {
                const listener = (event) => {
                    if (event.target.closest?.('.inline-drawer-toggle')) ui.onQrSetChange();
                };
                const dom = ui.dom;
                dom?.addEventListener('click', listener);
                token.listener = listener;
                cleanup.push(() => dom?.removeEventListener('click', listener));
            } else token.listener = old.listener;
            return false;
        }
        const set = QuickReplySet.get(ui.currentSet.value);
        token.release = pin(set);
        try {
            await hydrate(set);
            if (selection.get(ui) !== token || closed) {
                token.release();
                return false;
            }
            original.apply(ui, args);
            busy(ui, false);
            return true;
        } catch (error) {
            token.release();
            if (selection.get(ui) === token) {
                busy(ui, true);
                if (ui.qrList) ui.qrList.textContent = '读取失败，请重新选择集合重试。';
                if (!closed) onError(error);
            }
            return false;
        }
    }
    async function openContext(qr, build) {
        const releases = [],
            visited = new Set(),
            pinned = new Set();
        const load = async (set) => {
            if (!set || pinned.has(set)) return;
            pinned.add(set);
            releases.push(pin(set));
            await hydrate(set);
        };
        const visit = async (entry) => {
            if (!entry || visited.has(entry)) return;
            visited.add(entry);
            await load(owner(entry));
            for (const link of entry.contextList ?? []) {
                if (!link.set) continue;
                await load(link.set);
                const own = link.set.qrList.includes(entry);
                for (const child of link.set.qrList.filter((qr) => (own ? qr.isHidden && !!qr.icon : !qr.isHidden))) await visit(child);
            }
        };
        const release = () => {
            while (releases.length) releases.pop()();
        };
        try {
            await visit(qr);
            check();
            const menu = build();
            menus.add(menu);
            const hide = menu.hide;
            menu.hide = function (...args) {
                try {
                    return hide.apply(this, args);
                } finally {
                    release();
                    menus.delete(menu);
                }
            };
            return menu;
        } catch (error) {
            release();
            onError(error);
            throw error;
        }
    }
    const runtime = {
        check,
        syncColor,
        changeColor,
        clearColor,
        withSet,
        withQr,
        preview,
        openContext,
        owner,
        snapshot() {
            const values = [...states.values()];
            return {
                sets: values.length,
                loadedSets: values.filter((x) => x.loaded).length,
                bodyBytes: values.reduce((n, s) => n + (s.loaded ? s.set.qrList.reduce((size, qr) => size + bodyBytes(qr), 0) : 0), 0),
                pinnedSets: values.filter((x) => x.pins).length,
                dirtySets: values.filter((x) => x.dirty).length,
            };
        },
        dispose() {
            if (closed) return;
            closed = true;
            controller.abort();
            for (const abort of executions.keys()) abort?.abort('Account changed or page left', true);
            for (const token of selection.values()) token.release?.();
            selection.clear();
            for (const release of hovers.values()) release();
            hovers.clear();
            for (const menu of menus) menu.hide();
            for (const clean of cleanup) clean();
            for (const set of states.keys())
                for (const qr of set.qrList) {
                    qr.abortController?.abort?.();
                    qr.editorPopup?.completeCancelled?.();
                }
        },
    };
    globals[KEY] = runtime;
    return runtime;
}

/** Called at the native loadSets boundary; false leaves its original full-load path intact. */
export async function loadQuickReplyCatalog(
    classes,
    { globals = globalThis, client, fetchImpl = globals.fetch, getHeaders = classes.getRequestHeaders } = {},
) {
    globals.__tavernSprintQuickReplyLifecycle?.check();
    if (globals[KEY]) {
        globals[KEY].check();
        throw fail('已启动，请刷新后重试');
    }
    const lifetime = new AbortController();
    const pending = { check: () => lifetime.signal.throwIfAborted(), dispose: () => lifetime.abort() };
    globals[KEY] = pending;
    const fallback = () => {
        pending.check();
        if (globals[KEY] === pending) delete globals[KEY];
        return false;
    };
    const owned = !client;
    try {
        client ??= createEntityClient({ fetchImpl, getHeaders });
        const nativeAbort =
            classes.SlashCommandAbortController ??
            (await import('/scripts/slash-commands/SlashCommandAbortController.js')).SlashCommandAbortController;
        pending.check();
        const runtime = await activateQuickReplyCatalog({
            ...classes,
            SlashCommandAbortController: nativeAbort,
            client,
            getHeaders,
            globals,
            signal: lifetime.signal,
            pendingLifecycle: pending,
        });
        pending.check();
        const dispose = runtime.dispose;
        runtime.dispose = () => {
            dispose();
            if (owned) client.dispose();
        };
        return true;
    } catch (error) {
        if (owned) client?.dispose();
        if (error.name !== 'AbortError' && globals[KEY] === pending) {
            console.warn('Could not load the quick reply catalog:', error);
            return fallback();
        }
        globals[KEY]?.dispose();
        throw error;
    }
}
