use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufRead, BufReader},
    path::Path,
    sync::LazyLock,
    time::{Duration, SystemTime},
};

use axum::{Json, Router, http::StatusCode, response::Response, routing::post};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{
    AppState,
    accounts::{Profile, UserData},
    model_compat::status,
    storage,
};

const NEVER: i64 = 253_402_300_799_999;

#[derive(Default)]
pub struct Stats {
    value: Value,
    timestamp: f64,
    last_saved: f64,
}

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/stats/get", post(get))
        .route("/api/stats/recreate", post(recreate))
        .route("/api/stats/update", post(update))
}

fn now() -> u64 {
    storage::millis(SystemTime::now())
}

impl Stats {
    fn replace(&mut self, mut value: Value) {
        let timestamp = now();
        if value.is_object() {
            value["timestamp"] = json!(timestamp);
        }
        self.value = value;
        self.timestamp = timestamp as f64;
    }
}

fn persist(stats: &mut Stats, path: &Path) -> io::Result<()> {
    if stats.timestamp > stats.last_saved {
        storage::write_json(path, &stats.value)?;
        stats.last_saved = now() as f64;
    }
    Ok(())
}

pub fn initialize(user: &UserData) {
    let path = user.profile.join("stats.json");
    let loaded = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes).ok(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            eprintln!("Could not read {}: {error}", path.display());
            return;
        }
    };
    let result = match loaded {
        Some(value) => {
            let mut stats = user.stats.lock().unwrap();
            stats.timestamp = number(&value["timestamp"]);
            stats.value = value;
            Ok(())
        }
        None => regenerate(user).inspect(|_| flush(user)),
    };
    if let Err(error) = result {
        eprintln!("Could not initialize {}: {error}", path.display());
    }
}

pub fn flush(user: &UserData) {
    let path = user.profile.join("stats.json");
    if let Err(error) = persist(&mut user.stats.lock().unwrap(), &path) {
        eprintln!("Could not save {}: {error}", path.display());
    }
}

pub fn start(app: &AppState) -> tokio::task::JoinHandle<()> {
    let app = app.downgrade();
    tokio::spawn(async move {
        let period = Duration::from_secs(300);
        let start = tokio::time::Instant::now() + period;
        let mut interval = tokio::time::interval_at(start, period);
        loop {
            interval.tick().await;
            let Some(app) = app.upgrade() else { return };
            let _ = tokio::task::spawn_blocking(move || {
                for user in app.accounts.profile_data() {
                    flush(&user);
                }
            })
            .await;
        }
    })
}

async fn get(Profile(app): Profile) -> Response {
    let stats = app.user_data.stats.lock().unwrap();
    let value = if storage::truthy(&stats.value) {
        stats.value.clone()
    } else {
        json!({})
    };
    crate::model_compat::send_json_value(value)
}

async fn update(Profile(app): Profile, body: Option<Json<Value>>) -> Response {
    let body = body.map_or_else(|| json!({}), |Json(value)| value);
    if !storage::truthy(&body) {
        return status(StatusCode::BAD_REQUEST);
    }
    if !body.is_object() && !body.is_array() {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    app.user_data.stats.lock().unwrap().replace(body);
    status(StatusCode::OK)
}

async fn recreate(Profile(app): Profile) -> Response {
    let result = tokio::task::spawn_blocking(move || {
        regenerate(&app.user_data)?;
        for user in app.accounts.profile_data() {
            flush(&user);
        }
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(io::Error::other)
    .and_then(std::convert::identity);
    if let Err(error) = result {
        eprintln!("Could not recreate statistics: {error}");
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    }
    status(StatusCode::OK)
}

fn regenerate(user: &UserData) -> io::Result<()> {
    let characters = user.profile.join("characters");
    let chats = user.profile.join("chats");
    let mut result = Map::new();
    for entry in sorted_entries(&characters)? {
        let character = entry.file_name().to_string_lossy().into_owned();
        if character.ends_with(".png") {
            let folder = chats.join(character.replacen(".png", "", 1));
            result.insert(character, character_stats(&folder)?);
        }
    }
    user.stats.lock().unwrap().replace(Value::Object(result));
    Ok(())
}

fn sorted_entries(directory: &Path) -> io::Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(directory)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_cached_key(fs::DirEntry::file_name);
    Ok(entries)
}

struct Totals {
    generation_ms: f64,
    user_words: u64,
    character_words: u64,
    user_messages: u64,
    character_messages: u64,
    swipes: u64,
    first_chat: f64,
}

impl Default for Totals {
    fn default() -> Self {
        Self {
            generation_ms: 0.0,
            user_words: 0,
            character_words: 0,
            user_messages: 0,
            character_messages: 0,
            swipes: 0,
            first_chat: NEVER as f64,
        }
    }
}

impl Totals {
    fn add_message(&mut self, text: &str, user: bool) {
        let words = text
            .split(|character: char| !character.is_ascii_alphanumeric() && character != '_')
            .filter(|word| !word.is_empty())
            .count() as u64;
        if user {
            self.user_words += words;
            self.user_messages += 1;
        } else {
            self.character_words += words;
            self.character_messages += 1;
        }
    }

    fn merge(&mut self, chat: Self) {
        if !chat.generation_ms.is_nan() {
            self.generation_ms += chat.generation_ms;
        }
        self.user_words += chat.user_words;
        self.user_messages += chat.user_messages;
        self.character_words += chat.character_words;
        self.character_messages += chat.character_messages;
        self.swipes += chat.swipes;
        self.first_chat = minimum(self.first_chat, chat.first_chat);
    }
}

fn character_stats(folder: &Path) -> io::Result<Value> {
    let mut totals = Totals::default();
    let mut seen = HashSet::new();
    let mut size = 0;
    let mut last = 0;
    if folder.exists() {
        for entry in sorted_entries(folder)? {
            totals.merge(chat_stats(&entry.path(), &mut seen));
            let metadata = fs::metadata(entry.path())?;
            size += metadata.len();
            last = last.max(storage::millis(metadata.modified()?));
        }
    }
    Ok(json!({
        "total_gen_time": json_millis(totals.generation_ms),
        "user_word_count": totals.user_words,
        "non_user_word_count": totals.character_words,
        "user_msg_count": totals.user_messages,
        "non_user_msg_count": totals.character_messages,
        "total_swipe_count": totals.swipes,
        "chat_size": size,
        "date_last_chat": last,
        "date_first_chat": json_millis(totals.first_chat),
    }))
}

fn chat_stats(path: &Path, seen: &mut HashSet<[u8; 32]>) -> Totals {
    let mut totals = Totals::default();
    let Ok(file) = File::open(path) else {
        return totals;
    };
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    'lines: while let Ok(1..) = reader.read_until(b'\n', &mut line) {
        let Ok(message) = serde_json::from_str::<Value>(&String::from_utf8_lossy(&line)) else {
            line.clear();
            continue;
        };
        line.clear();
        let text = if storage::truthy(&message["mes"]) {
            let Some(text) = message["mes"].as_str() else {
                continue;
            };
            let digest = ring::digest::digest(&ring::digest::SHA256, text.as_bytes());
            if !seen.insert(digest.as_ref().try_into().expect("SHA-256 has 32 bytes")) {
                continue;
            }
            Some(text)
        } else {
            None
        };
        let swipes = if storage::truthy(&message["swipes"]) {
            sequence(&message["swipes"])
        } else {
            None
        };
        if let Some(duration) = generation_time(&message) {
            totals.generation_ms += duration;
            if storage::truthy(&message["swipes"]) && !storage::truthy(&message["swipe_info"]) {
                totals.generation_ms +=
                    duration * swipes.as_ref().map_or(f64::NAN, |items| items.len() as f64);
            }
        }
        let user = storage::truthy(&message["is_user"]);
        if let Some(text) = text {
            totals.add_message(text, user);
        }
        if let Some(swipes) = swipes {
            totals.swipes += swipes.len().saturating_sub(1) as u64;
            for swipe in swipes.iter().skip(1) {
                let Some(swipe) = swipe.as_str() else {
                    continue 'lines;
                };
                totals.add_message(swipe, user);
            }
        }
        if let Some(swipes) = message["swipe_info"].as_array() {
            for swipe in swipes.iter().skip(1) {
                if swipe.is_null() {
                    continue 'lines;
                }
                if let Some(duration) = generation_time(swipe) {
                    totals.generation_ms += duration;
                }
            }
        }
        if user {
            totals.first_chat = minimum(totals.first_chat, parse_timestamp(&message["send_date"]));
        }
    }
    totals
}

fn sequence(value: &Value) -> Option<std::borrow::Cow<'_, [Value]>> {
    if let Some(array) = value.as_array() {
        Some(std::borrow::Cow::Borrowed(array))
    } else {
        value.as_str().map(|text| {
            std::borrow::Cow::Owned(
                text.encode_utf16()
                    .map(|unit| {
                        let character =
                            char::from_u32(unit as u32).unwrap_or(char::REPLACEMENT_CHARACTER);
                        Value::String(character.to_string())
                    })
                    .collect(),
            )
        })
    }
}

fn generation_time(value: &Value) -> Option<f64> {
    let start = &value["gen_started"];
    let finish = &value["gen_finished"];
    (storage::truthy(start) && storage::truthy(finish)).then(|| date(finish) - date(start))
}

fn minimum(left: f64, right: f64) -> f64 {
    if left.is_nan() || right.is_nan() {
        f64::NAN
    } else {
        left.min(right)
    }
}

fn json_millis(millis: f64) -> Value {
    if millis.is_finite() && (i64::MIN as f64..i64::MAX as f64).contains(&millis) {
        json!(millis as i64)
    } else {
        json!(millis)
    }
}

fn number(value: &Value) -> f64 {
    value
        .as_f64()
        .or_else(|| value.as_str()?.trim().parse().ok())
        .unwrap_or(0.0)
}

fn date(value: &Value) -> f64 {
    if let Some(integer) = value.as_f64() {
        return truncate_date(integer);
    }
    let value = storage::string_coercion(Some(value));
    if let Ok(time) = DateTime::parse_from_rfc3339(&value) {
        return time.timestamp_millis() as f64;
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S%.f"] {
        if let Ok(time) = NaiveDateTime::parse_from_str(&value, format) {
            return local_time(time);
        }
    }
    if let Ok(time) = chrono::NaiveDate::parse_from_str(&value, "%Y-%m-%d") {
        return time
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis() as f64;
    }
    f64::NAN
}

fn local_time(time: NaiveDateTime) -> f64 {
    Local
        .from_local_datetime(&time)
        .earliest()
        .map_or(f64::NAN, |date| date.timestamp_millis() as f64)
}

fn truncate_date(number: f64) -> f64 {
    if number.abs() <= 8_640_000_000_000_000.0 {
        number.trunc()
    } else {
        f64::NAN
    }
}

fn parse_timestamp(value: &Value) -> f64 {
    static ISO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}(\.[0-9]+)?Z$").unwrap()
    });
    static HUMAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"([0-9]{4})-([0-9]{1,2})-([0-9]{1,2}) ?@([0-9]{1,2})h ?([0-9]{1,2})m ?([0-9]{1,2})s(?: ?([0-9]{1,3})ms)?").unwrap()
    });
    static MERIDIEM: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)([a-z]+) ([0-9]{1,2}), ([0-9]{4}) ([0-9]{1,2}):([0-9]{1,2})(am|pm)")
            .unwrap()
    });
    let text = value.as_str().unwrap_or_default();
    if value.is_number() || (!text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())) {
        let number = number(value);
        return if number.is_finite() && number >= 0.0 {
            truncate_date(number)
        } else {
            0.0
        };
    }
    if ISO.is_match(text) {
        return date(value);
    }
    if let Some(fields) = MERIDIEM.captures(text) {
        let case_sensitive_month = [
            "January",
            "February",
            "March",
            "April",
            "May",
            "June",
            "July",
            "August",
            "September",
            "October",
            "November",
            "December",
        ]
        .iter()
        .position(|month| *month == &fields[1]);
        let Some(month) = case_sensitive_month else {
            return f64::NAN;
        };
        let hour = fields[4].parse::<u32>().unwrap() % 12
            + if fields[6].eq_ignore_ascii_case("pm") {
                12
            } else {
                0
            };
        let timestamp = format!(
            "{}-{}-{:0>2}T{hour:02}:{:0>2}:00",
            &fields[3],
            month + 1,
            &fields[2],
            &fields[5]
        );
        return if month >= 9 {
            date(&json!(timestamp))
        } else {
            f64::NAN
        };
    }
    if let Some(fields) = HUMAN.captures(text) {
        let mut result = format!(
            "{}-{:0>2}-{:0>2}T{:0>2}:{:0>2}:{:0>2}",
            &fields[1], &fields[2], &fields[3], &fields[4], &fields[5], &fields[6]
        );
        if let Some(millis) = fields.get(7) {
            result.push_str(&format!(".{:0>3}", millis.as_str()));
        }
        result.push('Z');
        return date(&json!(result));
    }
    0.0
}
