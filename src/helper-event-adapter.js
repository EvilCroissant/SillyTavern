// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
import { createHelperEventRegistry } from './helper-event-registry.js';

export const HELPER_EVENT_ADAPTER_VERSION = 'helper-events-2';
const METHODS = {
    _eventOn: 'on',
    _eventOnce: 'once',
    _eventMakeFirst: 'first',
    _eventMakeLast: 'last',
    _eventRemoveListener: 'remove',
    _eventClearEvent: 'clearEvent',
    _eventClearListener: 'clearListener',
    _eventClearAll: 'clearAll',
};
const MESSAGE_KEYS = [
    'MESSAGE_SWIPED',
    'MESSAGE_SENT',
    'MESSAGE_RECEIVED',
    'MESSAGE_EDITED',
    'MESSAGE_UPDATED',
    'USER_MESSAGE_RENDERED',
    'CHARACTER_MESSAGE_RENDERED',
];
const IDENTIFIER = '[A-Za-z_$][\\w$]*';
const MARKER = '__tavernSprintHelperEventRegistry';
function unique(source, pattern) {
    const matches = [...source.matchAll(new RegExp(pattern, 'g'))];
    if (matches.length !== 1) throw Error('Helper event interface is not uniquely recognized');
    return matches[0];
}
// These narrowly selected functions contain no templates or regex literals. Reject
// unexpected lexical constructs rather than interpreting an arbitrary JS program.
function declaration(source, name) {
    const match = unique(source, `function ${name.replaceAll('$', '\\$')}\\(([^()]*)\\)\\{`);
    if (source.slice(Math.max(0, match.index - 6), match.index) === 'async ') throw Error('Async helper event interface is not supported');
    let depth = 1,
        at = match.index + match[0].length;
    for (; at < source.length && depth; at++) {
        const char = source[at];
        if ('\'"`/\\'.includes(char)) throw Error('Unsupported helper event function syntax');
        if (char === '{') depth++;
        if (char === '}') depth--;
    }
    if (depth) throw Error('Incomplete helper event function');
    return {
        name,
        start: match.index,
        headEnd: match.index + match[0].length,
        end: at,
        parameters: match[1].split(',').filter(Boolean),
        body: source.slice(match.index + match[0].length, at - 1),
    };
}

// A bounded acceptance grammar for the known event domain. These are normalized
// control/call shapes, not replacement implementations or a general JS parser.
function verifyEventDomain(source, methods, registerName, emitter, types) {
    const register = declaration(source, registerName);
    const eventMapName = unique(methods.remove.body, String.raw`let ${IDENTIFIER}=(${IDENTIFIER})\.call\(this,`)[1];
    const eventMap = declaration(source, eventMapName);
    const ensureName = unique(eventMap.body, String.raw`return (${IDENTIFIER})\(`)[1];
    const ownerMapName = unique(eventMap.body, String.raw`(${IDENTIFIER})\.call\(this\)`)[1];
    const ownerMap = declaration(source, ownerMapName);
    const ownerBinding = unique(ownerMap.body, String.raw`\((${IDENTIFIER}),(${IDENTIFIER})\.call\(this\),`);
    const handleName = unique(methods.on.body, String.raw`,(${IDENTIFIER})\.call\(this,`)[1];
    const roles = {
        [registerName]: 'register',
        [eventMapName]: 'eventMap',
        [ownerMapName]: 'ownerMap',
        [ensureName]: 'ensure',
        [ownerBinding[1]]: 'owners',
        [ownerBinding[2]]: 'ownerId',
        [handleName]: 'handle',
        [methods.remove.name]: 'remove',
        [emitter]: 'emitter',
        [types]: 'types',
    };
    if (new Set(Object.values(roles)).size !== 10) throw Error('Helper event dependency roles overlap');
    unique(source, String.raw`var ${ownerBinding[1].replaceAll('$', String.raw`\$`)}=new Map;`);
    const reserved = new Set([
        'return',
        'let',
        'if',
        'new',
        'this',
        'Map',
        'parseInt',
        'isNaN',
        'void',
        'get',
        'set',
        'has',
        'call',
        'delete',
        'removeListener',
        'on',
        'once',
        'makeFirst',
        'makeLast',
        'some',
        'forEach',
        'stop',
        ...MESSAGE_KEYS,
    ]);
    function shape(entry, parameters, parts, defaults = false) {
        if (
            entry.parameters.length !== parameters ||
            !entry.parameters.every((value, index) => {
                if (defaults && index === 2) {
                    if (!value.endsWith('={}')) return false;
                    value = value.slice(0, -3);
                }
                return new RegExp(`^${IDENTIFIER}$`).test(value);
            })
        )
            throw Error('Helper event parameter behavior changed');
        const locals = new Map(entry.parameters.map((value, index) => [value.split('=')[0], `p${index}`]));
        let count = 0;
        const normalized = entry.body
            .replace(/[A-Za-z_$][\w$]*/g, (name) => {
                if (reserved.has(name)) return name;
                if (roles[name]) return roles[name];
                if (!locals.has(name)) locals.set(name, `v${count++}`);
                return locals.get(name);
            })
            .replace(/\s+/g, '');
        if (normalized !== parts.join('').replace(/\s+/g, '')) throw Error('Helper event control or call structure changed');
    }
    shape(declaration(source, ensureName), 3, ['let v0=p0.get(p1);', 'if(v0)return v0;', 'let v1=p2();', 'return p0.set(p1,v1),v1']);
    shape(ownerMap, 0, ['return ensure(owners,ownerId.call(this),()=>new Map)']);
    shape(eventMap, 1, ['return ensure(ownerMap.call(this),p0,()=>new Map)']);
    shape(declaration(source, handleName), 2, ['return {stop:()=>remove.call(this,p0,p1)}']);
    shape(
        register,
        3,
        [
            'return ensure(eventMap.call(this,p0),p1,()=>{',
            'let v0=(...v1)=>{',
            'if(!eventMap.call(this,p0)?.has(p1)){emitter.removeListener(p0,v0);return}',
            `if([${MESSAGE_KEYS.map((key) => `types.${key}`).join(',')}].some(p1=>p1===p0)`,
            '&&(v1[0]=parseInt(v1[0]),isNaN(v1[0])))return;',
            'let v2=p1(...v1);return p2.once&&remove.call(this,p0,p1),v2',
            '};return v0})',
        ],
        true,
    );
    for (const [method, native] of [
        ['on', 'on'],
        ['once', 'once'],
        ['first', 'makeFirst'],
        ['last', 'makeLast'],
    ])
        shape(methods[method], 2, [
            `let v0=register.call(this,p0,p1${method === 'once' ? ',{once:!0}' : ''});`,
            `return emitter.${native}(p0,v0),handle.call(this,p0,v0)`,
        ]);
    shape(methods.remove, 2, [
        'let v0=eventMap.call(this,p0);if(v0){let v1=v0.get(p1);',
        'v1&&(v0.delete(p1),emitter.removeListener(p0,v1))}',
    ]);
    shape(methods.clearEvent, 1, ['eventMap.call(this,p0)?.forEach((v0,v1)=>{remove.call(this,p0,v1)})']);
    shape(methods.clearListener, 1, ['ownerMap.call(this).forEach((v0,v1)=>{remove.call(this,v1,p0)})']);
    shape(methods.clearAll, 0, [
        'ownerMap.call(this).forEach((v0,v1)=>{v0.forEach((v0,v2)=>{remove.call(this,v1,v2)})}),',
        'owners.delete(ownerId.call(this))',
    ]);
}

// This supported build ends with one independent relative-map comment. A final
// line without quote/backtick/comment terminators cannot be template/string data
// in a valid module. Other layouts stay original rather than guessing lexically.
export function withoutSourceMapTrailer(source) {
    const trailer = /(?:^|\r?\n)[ \t]*\/\/# sourceMappingURL=[A-Za-z0-9_./-]+[ \t]*(?:\r?\n)?$/.exec(source);
    if (trailer) return source.slice(0, trailer.index);
    if (source.includes('sourceMappingURL=')) throw Error('Helper source-map trailer is not recognized');
    return source;
}

/** Adapt only the verified event interface; retain upstream implementations for opt-out. */
export function adaptHelperEvents(source) {
    try {
        if (source.includes(MARKER)) throw Error('Helper entry is already adapted');
        const moduleSource = withoutSourceMapTrailer(source);
        const declarations = {};
        for (const [api, method] of Object.entries(METHODS)) {
            const binding = unique(source, `${api}:(${IDENTIFIER})(?=[,}])`)[1];
            declarations[method] = declaration(source, binding);
            const expected = method === 'clearAll' ? 0 : ['clearEvent', 'clearListener'].includes(method) ? 1 : 2;
            if (declarations[method].parameters.length !== expected) throw Error('Helper event arguments changed');
        }
        const on = declarations.on;
        const emitter = unique(on.body, `(${IDENTIFIER})\\.on\\(`)[1];
        const register = unique(on.body, `let ${IDENTIFIER}=(${IDENTIFIER})\\.call\\(this,`)[1];
        for (const [method, native] of [
            ['once', 'once'],
            ['first', 'makeFirst'],
            ['last', 'makeLast'],
        ]) {
            if (
                !declarations[method].body.includes(`${emitter}.${native}(`) ||
                !declarations[method].body.includes(`${register}.call(this,`)
            )
                throw Error('Helper event dependencies changed');
        }
        if (!declarations.remove.body.includes(`${emitter}.removeListener(`) || !declarations.clearAll.body.includes('.delete('))
            throw Error('Helper cleanup dependencies changed');
        const registration = declaration(source, register);
        const eventTypes = unique(registration.body, `(${IDENTIFIER})\\.MESSAGE_SWIPED`)[1];
        const normalizedEvents = unique(registration.body, '\\[([^\\[\\]]+)\\]\\.some\\(')[1];
        if (normalizedEvents !== MESSAGE_KEYS.map((key) => `${eventTypes}.${key}`).join(',') || !registration.body.includes('parseInt('))
            throw Error('Helper message event normalization changed');
        verifyEventDomain(source, declarations, register, emitter, eventTypes);
        const legacy = Object.entries(declarations)
            .map(([method, entry]) => `${method}:__tavernSprintOriginal_${entry.name}`)
            .join(',');
        const registry = `\nconst ${MARKER}=(${createHelperEventRegistry.toString()})({emitter:${emitter},original:{${legacy}},diagnostics:globalThis.__tavernSprintHelperEventsState??=( {active:false,registered:0,released:0,activeListeners:0,activatedOwners:0}),enabled:()=>true,messageEvents:()=>[${MESSAGE_KEYS.map((key) => `${eventTypes}.${key}`).join(',')}]});\n`;
        let result = moduleSource;
        for (const [method, entry] of Object.entries(declarations).sort((a, b) => b[1].start - a[1].start)) {
            const originalHead = `function ${entry.name}(`;
            const original = result.slice(entry.start, entry.end).replace(originalHead, `function __tavernSprintOriginal_${entry.name}(`);
            const dispatch = `function ${entry.name}(...args){return ${MARKER}.call(this,${JSON.stringify(method)},args)}`;
            result = result.slice(0, entry.start) + original + dispatch + result.slice(entry.end);
        }
        const first = Math.min(...Object.values(declarations).map((entry) => entry.start));
        result = result.slice(0, first) + registry + result.slice(first);
        return { supported: true, reason: '', source: result, adapterVersion: HELPER_EVENT_ADAPTER_VERSION };
    } catch (error) {
        return { supported: false, reason: error.message, source };
    }
}
