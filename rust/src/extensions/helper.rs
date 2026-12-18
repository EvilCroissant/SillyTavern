// Adapted from TavernSprint (SanQianQVQ), a6195eb. SPDX-License-Identifier: AGPL-3.0-only
use std::{
    collections::{HashMap, HashSet},
    sync::LazyLock,
};

use regex::{Captures, Regex};

const METHODS: [(&str, &str, usize); 8] = [
    ("_eventOn", "on", 2),
    ("_eventOnce", "once", 2),
    ("_eventMakeFirst", "first", 2),
    ("_eventMakeLast", "last", 2),
    ("_eventRemoveListener", "remove", 2),
    ("_eventClearEvent", "clearEvent", 1),
    ("_eventClearListener", "clearListener", 1),
    ("_eventClearAll", "clearAll", 0),
];
const MESSAGE_KEYS: [&str; 7] = [
    "MESSAGE_SWIPED",
    "MESSAGE_SENT",
    "MESSAGE_RECEIVED",
    "MESSAGE_EDITED",
    "MESSAGE_UPDATED",
    "USER_MESSAGE_RENDERED",
    "CHARACTER_MESSAGE_RENDERED",
];
const IDENTIFIER: &str = r"[A-Za-z_$][A-Za-z0-9_$]*";
const MARKER: &str = "__tavernSprintHelperEventRegistry";
static IDENTIFIERS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(IDENTIFIER).expect("JavaScript identifier pattern"));

struct Declaration<'a> {
    name: &'a str,
    start: usize,
    end: usize,
    parameters: Vec<&'a str>,
    body: &'a str,
}

fn unique<'a>(source: &'a str, pattern: &str) -> Option<Captures<'a>> {
    let pattern = Regex::new(pattern).ok()?;
    let mut matches = pattern.captures_iter(source);
    let found = matches.next()?;
    matches.next().is_none().then_some(found)
}

fn binding<'a>(source: &'a str, pattern: &str) -> Option<&'a str> {
    Some(unique(source, pattern)?.get(1)?.as_str())
}

fn declaration<'a>(source: &'a str, name: &'a str) -> Option<Declaration<'a>> {
    let entry = unique(
        source,
        &format!(r"function {}\(([^()]*)\)\{{", regex::escape(name)),
    )?;
    let head = entry.get(0)?;
    if source[..head.start()].ends_with("async ") {
        return None;
    }
    let mut depth = 1;
    for (index, byte) in source.as_bytes()[head.end()..].iter().enumerate() {
        match byte {
            b'\'' | b'"' | b'\x60' | b'/' | b'\\' => return None,
            b'{' => depth += 1,
            b'}' => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            let end = head.end() + index;
            return Some(Declaration {
                name,
                start: head.start(),
                end: end + 1,
                parameters: entry
                    .get(1)?
                    .as_str()
                    .split(',')
                    .filter(|part| !part.is_empty())
                    .collect(),
                body: &source[head.end()..end],
            });
        }
    }
    None
}

fn compact(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_whitespace() && *ch != '\u{feff}')
        .collect()
}

fn shape(
    entry: &Declaration<'_>,
    parameters: usize,
    expected: &str,
    roles: &HashMap<&str, &str>,
    default: bool,
) -> Option<()> {
    if entry.parameters.len() != parameters {
        return None;
    }
    let mut locals = HashMap::new();
    for (index, parameter) in entry.parameters.iter().enumerate() {
        let name = if default && index == 2 {
            parameter.strip_suffix("={}")?
        } else {
            parameter
        };
        let identifier = IDENTIFIERS.find(name)?;
        if identifier.as_str() != name {
            return None;
        }
        locals.insert(name.to_owned(), format!("p{index}"));
    }
    let mut next = 0;
    let normalized = IDENTIFIERS.replace_all(entry.body, |part: &Captures<'_>| {
        let name = part.get(0).expect("matching identifier").as_str();
        if MESSAGE_KEYS.contains(&name)
            || matches!(
                name,
                "return"
                    | "let"
                    | "if"
                    | "new"
                    | "this"
                    | "Map"
                    | "parseInt"
                    | "isNaN"
                    | "void"
                    | "get"
                    | "set"
                    | "has"
                    | "call"
                    | "delete"
                    | "removeListener"
                    | "on"
                    | "once"
                    | "makeFirst"
                    | "makeLast"
                    | "some"
                    | "forEach"
                    | "stop"
            )
        {
            return name.to_owned();
        }
        if let Some(role) = roles.get(name) {
            return (*role).to_owned();
        }
        locals
            .entry(name.to_owned())
            .or_insert_with(|| {
                let symbol = format!("v{next}");
                next += 1;
                symbol
            })
            .clone()
    });
    (compact(&normalized) == compact(expected)).then_some(())
}

fn verify(
    source: &str,
    methods: &[Declaration<'_>],
    register: &Declaration<'_>,
    emitter: &str,
    types: &str,
) -> Option<()> {
    let event_map_name = binding(
        methods[4].body,
        &format!(r"let {IDENTIFIER}=({IDENTIFIER})\.call\(this,"),
    )?;
    let event_map = declaration(source, event_map_name)?;
    let ensure_name = binding(event_map.body, &format!(r"return ({IDENTIFIER})\("))?;
    let owner_map_name = binding(event_map.body, &format!(r"({IDENTIFIER})\.call\(this\)"))?;
    let owner_map = declaration(source, owner_map_name)?;
    let owner_binding = unique(
        owner_map.body,
        &format!(r"\(({IDENTIFIER}),({IDENTIFIER})\.call\(this\),"),
    )?;
    let owners = owner_binding.get(1)?.as_str();
    let owner_id = owner_binding.get(2)?.as_str();
    let handle = binding(methods[0].body, &format!(r",({IDENTIFIER})\.call\(this,"))?;
    let roles = HashMap::from([
        (register.name, "register"),
        (event_map_name, "eventMap"),
        (owner_map_name, "ownerMap"),
        (ensure_name, "ensure"),
        (owners, "owners"),
        (owner_id, "ownerId"),
        (handle, "handle"),
        (methods[4].name, "remove"),
        (emitter, "emitter"),
        (types, "types"),
    ]);
    if roles.len() != 10 {
        return None;
    }
    unique(source, &format!("var {}=new Map;", regex::escape(owners)))?;
    shape(
        &declaration(source, ensure_name)?,
        3,
        "let v0=p0.get(p1);if(v0)return v0;let v1=p2();return p0.set(p1,v1),v1",
        &roles,
        false,
    )?;
    shape(
        &owner_map,
        0,
        "return ensure(owners,ownerId.call(this),()=>new Map)",
        &roles,
        false,
    )?;
    shape(
        &event_map,
        1,
        "return ensure(ownerMap.call(this),p0,()=>new Map)",
        &roles,
        false,
    )?;
    shape(
        &declaration(source, handle)?,
        2,
        "return {stop:()=>remove.call(this,p0,p1)}",
        &roles,
        false,
    )?;
    let events = format_events("types");
    let registration = format!(
        concat!(
            "return ensure(eventMap.call(this,p0),p1,()=>{{",
            "let v0=(...v1)=>{{",
            "if(!eventMap.call(this,p0)?.has(p1)){{emitter.removeListener(p0,v0);return}}",
            "if([{events}].some(p1=>p1===p0)&&(v1[0]=parseInt(v1[0]),isNaN(v1[0])))return;",
            "let v2=p1(...v1);return p2.once&&remove.call(this,p0,p1),v2",
            "}};return v0}})"
        ),
        events = events
    );
    shape(register, 3, &registration, &roles, true)?;
    for (index, native) in ["on", "once", "makeFirst", "makeLast"]
        .into_iter()
        .enumerate()
    {
        let once = if index == 1 { ",{once:!0}" } else { "" };
        let expected = format!(
            "let v0=register.call(this,p0,p1{once});return emitter.{native}(p0,v0),handle.call(this,p0,v0)"
        );
        shape(&methods[index], 2, &expected, &roles, false)?;
    }
    for (index, params, expected) in [
        (
            4,
            2,
            "let v0=eventMap.call(this,p0);if(v0){let v1=v0.get(p1);v1&&(v0.delete(p1),emitter.removeListener(p0,v1))}",
        ),
        (
            5,
            1,
            "eventMap.call(this,p0)?.forEach((v0,v1)=>{remove.call(this,p0,v1)})",
        ),
        (
            6,
            1,
            "ownerMap.call(this).forEach((v0,v1)=>{remove.call(this,v1,p0)})",
        ),
        (
            7,
            0,
            "ownerMap.call(this).forEach((v0,v1)=>{v0.forEach((v0,v2)=>{remove.call(this,v1,v2)})}),owners.delete(ownerId.call(this))",
        ),
    ] {
        shape(&methods[index], params, expected, &roles, false)?;
    }
    Some(())
}

fn format_events(types: &str) -> String {
    MESSAGE_KEYS
        .iter()
        .map(|key| format!("{types}.{key}"))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn adapt(source: &str) -> Option<String> {
    if source.contains(MARKER) {
        return None;
    }
    static TRAILER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?:^|\r?\n)[ \t]*//# sourceMappingURL=[A-Za-z0-9_./-]+[ \t]*(?:\r?\n)?$")
            .expect("supported source map trailer pattern")
    });
    let module = match TRAILER.find(source) {
        Some(trailer) => &source[..trailer.start()],
        None if source.contains("sourceMappingURL=") => return None,
        None => source,
    };
    let mut declarations = Vec::with_capacity(METHODS.len());
    for (api, _, count) in METHODS {
        let name = binding(source, &format!(r"{api}:({IDENTIFIER})[,}}]"))?;
        let entry = declaration(source, name)?;
        if entry.parameters.len() != count || entry.end > module.len() {
            return None;
        }
        declarations.push(entry);
    }
    let names: HashSet<_> = declarations.iter().map(|entry| entry.name).collect();
    if names.len() != declarations.len() {
        return None;
    }
    let on = &declarations[0];
    let emitter = binding(on.body, &format!(r"({IDENTIFIER})\.on\("))?;
    let register_name = binding(
        on.body,
        &format!(r"let {IDENTIFIER}=({IDENTIFIER})\.call\(this,"),
    )?;
    let register = declaration(source, register_name)?;
    let types = binding(register.body, &format!(r"({IDENTIFIER})\.MESSAGE_SWIPED"))?;
    let events = format_events(types);
    if binding(register.body, r"\[([^\[\]]+)\]\.some\(")? != events {
        return None;
    }
    verify(source, &declarations, &register, emitter, types)?;
    let legacy = METHODS
        .iter()
        .zip(&declarations)
        .map(|((_, method, _), entry)| format!("{method}:__tavernSprintOriginal_{}", entry.name))
        .collect::<Vec<_>>()
        .join(",");
    let browser_code = include_str!("helper_event_registry.js");
    let (_, registry) = browser_code.split_once("export ")?;
    let registry = registry.trim_end();
    let insertion = format!(
        concat!(
            "\nconst {marker}=({registry})({{emitter:{emitter},original:{{{legacy}}},",
            "diagnostics:globalThis.__tavernSprintHelperEventsState??=( {{active:false,registered:0,released:0,activeListeners:0,activatedOwners:0}}),",
            "enabled:()=>true,messageEvents:()=>[{events}]}});\n"
        ),
        marker = MARKER,
        registry = registry,
        emitter = emitter,
        legacy = legacy,
        events = events
    );
    let mut edits: Vec<_> = METHODS.iter().zip(declarations).collect();
    edits.sort_by_key(|(_, entry)| std::cmp::Reverse(entry.start));
    let mut source = module.to_owned();
    for ((_, method, _), entry) in &edits {
        if !source.is_char_boundary(entry.end) {
            return None;
        }
        let original = format!(
            "function __tavernSprintOriginal_{}{}",
            entry.name,
            &module[entry.start + 9 + entry.name.len()..entry.end]
        );
        let dispatch = format!(
            r#"function {}(...args){{return {MARKER}.call(this,"{method}",args)}}"#,
            entry.name
        );
        source.replace_range(entry.start..entry.end, &(original + &dispatch));
    }
    source.insert_str(edits.last()?.1.start, &insertion);
    Some(source)
}
