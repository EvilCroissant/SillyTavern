// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
/** Self-contained browser code, embedded into the supported helper entry without imports. */
export function createHelperEventRegistry({ emitter, original, enabled, messageEvents, diagnostics }) {
    const owners = new WeakMap();
    function stateFor(owner) {
        let state = owners.get(owner);
        if (!state) {
            state = { fixed: enabled(), events: new Map() };
            owners.set(owner, state);
            if (state.fixed && diagnostics) {
                diagnostics.active = true;
                diagnostics.activatedOwners++;
            }
        }
        return state;
    }
    function remove(state, event, listener, expected) {
        const listeners = state.events.get(event),
            record = listeners?.get(listener);
        if (!record || (expected && expected !== record)) return;
        listeners.delete(listener);
        if (diagnostics) {
            diagnostics.released++;
            diagnostics.activeListeners--;
        }
        emitter.removeListener(event, record.wrapper);
        if (!listeners.size) state.events.delete(event);
    }
    return function dispatch(method, args) {
        const owner = this;
        let state = owners.get(owner);
        const registering = ['on', 'once', 'first', 'last'].includes(method);
        if (!state && registering) state = stateFor(owner);
        if (!state || !state.fixed) {
            try {
                return original[method].apply(owner, args);
            } finally {
                if (method === 'clearAll') owners.delete(owner);
            }
        }
        const [event, listener] = args;
        if (registering) {
            let listeners = state.events.get(event);
            if (!listeners) {
                listeners = new Map();
                state.events.set(event, listeners);
            }
            let record = listeners.get(listener);
            const existing = Boolean(record);
            if (!record) {
                record = { wrapper: undefined };
                record.wrapper = (...values) => {
                    if (state.events.get(event)?.get(listener) !== record) {
                        emitter.removeListener(event, record.wrapper);
                        return;
                    }
                    if (method === 'once') remove(state, event, listener, record);
                    if (messageEvents().includes(event)) {
                        values[0] = parseInt(values[0]);
                        if (Number.isNaN(values[0])) return;
                    }
                    return listener(...values);
                };
                listeners.set(listener, record);
                if (diagnostics) {
                    diagnostics.registered++;
                    diagnostics.activeListeners++;
                }
            }
            if (method === 'first') emitter.makeFirst(event, record.wrapper);
            else if (method === 'last') emitter.makeLast(event, record.wrapper);
            else if (!existing) emitter.on(event, record.wrapper);
            return { stop: () => remove(state, event, listener, record) };
        }
        if (method === 'remove') remove(state, event, listener);
        else if (method === 'clearEvent') {
            for (const callback of [...(state.events.get(event)?.keys() || [])]) remove(state, event, callback);
        } else if (method === 'clearListener') {
            for (const type of [...state.events.keys()]) remove(state, type, event);
        } else if (method === 'clearAll') {
            for (const [type, listeners] of [...state.events]) for (const callback of [...listeners.keys()]) remove(state, type, callback);
            owners.delete(owner);
        }
    };
}
