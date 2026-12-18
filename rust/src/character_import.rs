use crate::accounts::Profile;

use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
    path::Path,
    time::SystemTime,
};

use axum::{
    Json, Router,
    extract::Request,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::{
    ApiError, ApiResult, App, AppState, byaf::Byaf, characters, charx::Charx, files, storage,
};

const DEFAULT_AVATAR: &[u8] = include_bytes!("../../public/img/ai4.png");

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/characters/import", post(import))
}

async fn import(Profile(app): Profile, request: Request) -> Response {
    let Ok((form, Some(upload))) = characters::character_form(request, &app).await else {
        return (StatusCode::BAD_REQUEST, "Bad Request").into_response();
    };
    match storage::blocking(move || import_file(&app, form, &upload)).await {
        Ok(Some(name)) => Json(json!({ "file_name": name })).into_response(),
        Ok(None) => (StatusCode::BAD_REQUEST, "Bad Request").into_response(),
        Err(_) => Json(json!({ "error": true })).into_response(),
    }
}

fn import_file(app: &App, form: Value, upload: &[u8]) -> ApiResult<Option<String>> {
    let format = form["file_type"].as_str().unwrap_or_default();
    let mut archive = None;
    let mut byaf = None;
    let mut source: Value = match format {
        "json" => serde_json::from_slice(upload).map_err(ApiError::internal)?,
        "yaml" | "yml" => serde_yaml::from_slice(upload).map_err(ApiError::internal)?,
        "png" => {
            serde_json::from_str(&characters::png_metadata(upload)?).map_err(ApiError::internal)?
        }
        "charx" => {
            let (card, assets) = Charx::open(upload)?;
            archive = Some(assets);
            card
        }
        "byaf" => {
            let (card, assets) = Byaf::open(upload)?;
            byaf = Some(assets);
            card
        }
        _ => return Err(ApiError::bad("Unsupported character format")),
    };
    if !source.is_object() {
        return Err(ApiError::bad("Invalid character card"));
    }
    let preserved = form["preserved_name"]
        .as_str()
        .and_then(|name| Path::new(name).file_stem())
        .and_then(|name| name.to_str())
        .map(storage::sanitize_filename)
        .filter(|name| !name.is_empty());
    let _lock = app.user_data.writes.blocking_lock();
    let now = SystemTime::now();
    let mut card = if byaf.is_some() {
        characters::project_spec(&mut source);
        source["chat"] = json!(format!(
            "{} - {}",
            storage::string_coercion(source.get("name")),
            storage::humanized_date_time(now)
        ));
        source["create_date"] = json!(storage::iso_date(now));
        source
    } else if matches!(format, "yaml" | "yml") {
        let name = storage::sanitize_filename(source["name"].as_str().unwrap_or_default());
        legacy_card(&app.user_data.profile, &source, &name, format, now)
    } else if source.get("spec").is_some() {
        if archive.is_none()
            && let Err(error) = import_risu_sprites(&app.user_data.profile, &mut source)
        {
            eprintln!("Could not import character sprites: {}", error.1);
        }
        if storage::truthy(&source["data"]["name"]) {
            let value = storage::string(&source["data"], "name")?;
            source["data"]["name"] = json!(storage::sanitize_filename(value));
        }
        let name = source["data"]["name"]
            .as_str()
            .filter(|name| !name.is_empty())
            .or_else(|| source["name"].as_str())
            .ok_or_else(|| ApiError::bad("Missing character name"))?;
        let name = storage::sanitize_filename(name);
        source["name"] = json!(name);
        source["fav"] = json!(false);
        if !source["data"].is_object() {
            source["data"] = json!({});
        }
        if !source["data"]["extensions"].is_object() {
            source["data"]["extensions"] = json!({});
        }
        source["data"]["extensions"]["fav"] = json!(false);
        characters::project_spec(&mut source);
        if archive.is_some() {
            source.as_object_mut().unwrap().shift_remove("chat");
        } else {
            source["chat"] = json!(format!("{} - {}", name, storage::humanized_date_time(now)));
        }
        source["create_date"] = json!(storage::iso_date(now));
        source
    } else if source.get("name").is_some() || format == "png" {
        let name = storage::sanitize_filename(source["name"].as_str().unwrap_or_default());
        legacy_card(&app.user_data.profile, &source, &name, format, now)
    } else if let Some(name) = source.get("char_name") {
        let name = storage::sanitize_filename(name.as_str().unwrap_or_default());
        legacy_card(&app.user_data.profile, &source, &name, "gradio", now)
    } else {
        return Ok(None);
    };
    let archive_name = byaf.as_ref().map(|archive| archive.filename(&card));
    let name = match preserved.as_deref() {
        Some(name) => name.to_owned(),
        None => characters::unique_character_name(
            &app.user_data.profile,
            archive_name
                .as_deref()
                .or_else(|| card["name"].as_str())
                .unwrap_or_default(),
        )?,
    };
    if name.is_empty() {
        return Ok(None);
    }
    let filename = format!("{name}.png");
    let target = storage::path(&app.user_data.profile, &["characters", &filename])?;
    let archive_avatar = if let Some(archive) = byaf.as_mut() {
        archive.avatar_and_assets(
            &app.user_data.profile,
            &name,
            &mut card,
            form.get("user_name"),
            preserved.is_some(),
        )?
    } else {
        archive.as_mut().and_then(|archive| {
            archive.avatar_and_assets(
                &app.user_data.profile,
                card["name"].as_str().unwrap_or_default(),
            )
        })
    };
    let archive_png = archive_avatar
        .as_deref()
        .and_then(|bytes| characters::image_png(bytes, None).ok());
    storage::atomic_write(&target, |output| {
        if format == "png" {
            return characters::write_card_png(&mut &upload[..], output, &card);
        }
        if let Some(bytes) = archive_png.as_deref() {
            return characters::write_card_png(&mut &bytes[..], output, &card);
        }
        if archive.is_none() && byaf.is_none() && preserved.is_some() && target.is_file() {
            let mut input = BufReader::new(File::open(&target)?);
            return characters::write_card_png(&mut input, output, &card);
        }
        characters::write_card_png(&mut &DEFAULT_AVATAR[..], output, &card)
    })?;
    if preserved.is_some() {
        let thumbnail =
            storage::path(&app.user_data.profile, &["thumbnails", "avatar", &filename])?;
        match fs::remove_file(thumbnail) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(Some(name))
}

fn legacy_card(profile: &Path, source: &Value, name: &str, format: &str, now: SystemTime) -> Value {
    let (description, greeting, examples, scenario) = match format {
        "yaml" | "yml" => ("context", "greeting", "", ""),
        "gradio" => (
            "char_persona",
            "char_greeting",
            "example_dialogue",
            "world_scenario",
        ),
        _ => ("description", "first_mes", "mes_example", "scenario"),
    };
    let field = |field: &str| {
        source
            .get(field)
            .filter(|value| !value.is_null())
            .cloned()
            .unwrap_or(json!(""))
    };
    let notes = match source
        .get("creatorcomment")
        .filter(|value| !value.is_null())
    {
        Some(notes) => notes.clone(),
        None => json!(
            source["creator_notes"]
                .as_str()
                .unwrap_or_default()
                .replacen("Creator's notes go here.", "", 1)
        ),
    };
    let chat_name = if format == "gradio" {
        "undefined"
    } else {
        name
    };
    let chat = format!("{chat_name} - {}", storage::humanized_date_time(now));
    let date = storage::iso_date(now);
    let yaml = matches!(format, "yaml" | "yml");
    let original = json!({
        "name": name,
        "description": field(description),
        "creatorcomment": if yaml { json!("") } else { notes },
        "personality": if format == "gradio" || yaml { json!("") } else { field("personality") },
        "first_mes": field(greeting),
        "avatar": "none",
        "chat": chat,
        "mes_example": field(examples),
        "scenario": field(scenario),
        "create_date": date,
        "talkativeness": if yaml { json!(0.5) } else { source.get("talkativeness").filter(|value| !value.is_null()).cloned().unwrap_or(json!(0.5)) },
        "creator": if yaml { json!("") } else { field("creator") },
        "tags": if yaml { json!("") } else { field("tags") },
    });
    let mut card = characters::card_from_form(
        &json!({
            "json_data": original.to_string(),
            "ch_name": name,
            "description": original["description"],
            "personality": original["personality"],
            "first_mes": original["first_mes"],
            "mes_example": original["mes_example"],
            "scenario": original["scenario"],
            "creator_notes": original["creatorcomment"],
            "creator": original["creator"],
            "talkativeness": original["talkativeness"],
            "tags": original["tags"],
        }),
        profile,
        now,
    );
    card["chat"] = json!(chat);
    card["create_date"] = json!(date);
    card
}

fn import_risu_sprites(profile: &Path, source: &mut Value) -> ApiResult<()> {
    let name = storage::sanitize_filename(source["data"]["name"].as_str().unwrap_or_default());
    if name.is_empty() {
        return Ok(());
    }
    let Some(risu) = source
        .pointer_mut("/data/extensions/risuai")
        .and_then(Value::as_object_mut)
    else {
        return Ok(());
    };
    let images = ["additionalAssets", "emotions"]
        .into_iter()
        .filter_map(|key| risu.get(key)?.as_array())
        .flatten();
    let mut images = images.peekable();
    if images.peek().is_none() {
        return Ok(());
    }
    let directory = storage::path(profile, &["characters", &name])?;
    fs::create_dir_all(&directory)?;
    let existing = fs::read_dir(&directory)?.collect::<io::Result<Vec<_>>>()?;
    for image in images {
        let label = image[0]
            .as_str()
            .ok_or_else(|| ApiError::bad("Invalid RisuAI sprite label"))?;
        if existing
            .iter()
            .any(|entry| entry.path().file_stem().is_some_and(|name| name == label))
        {
            continue;
        }
        let image = image[1]
            .as_str()
            .ok_or_else(|| ApiError::bad("Invalid RisuAI sprite data"))?;
        let name = storage::sanitize_filename(&format!("{label}.png"));
        let path = storage::path(&directory, &[&name])?;
        let bytes = files::decode_base64(image)?;
        storage::atomic_write(&path, |output| output.write_all(&bytes))?;
    }
    risu.shift_remove("additionalAssets");
    risu.shift_remove("emotions");
    Ok(())
}
