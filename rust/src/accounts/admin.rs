use std::{fs, io};

use axum::{
    Extension, Json,
    http::StatusCode,
    response::{Html, IntoResponse, Response},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use openssl::rand;
use serde_json::{Value, json};
use unicode_normalization::char::decompose_canonical;

use super::{
    DEFAULT_HANDLE, Identity, Session, account_result, body_error, datum_path, error, forbidden,
    get_user, has_password, list_users, now, password_hash, password_matches, save_user, status,
    user_view, write_datum,
};
use crate::{ApiResult, App, AppState, chat_backups, storage};

pub(super) async fn admin_list(Extension(identity): Extension<Identity>) -> Response {
    if !identity.is_admin() {
        return forbidden();
    }
    account_result(
        storage::blocking(move || {
            let users: Vec<_> = list_users(&identity.app.data_root)?
                .iter()
                .map(|user| user_view(&identity.app, user, true, true))
                .collect();
            Ok(Json(users).into_response())
        })
        .await,
    )
}

fn slug(value: &Value) -> String {
    let value = storage::string_coercion(Some(value)).to_lowercase();
    let mut deburred = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            'æ' => deburred.push_str("ae"),
            'œ' => deburred.push_str("oe"),
            'ß' => deburred.push_str("ss"),
            'þ' => deburred.push_str("th"),
            'ĳ' => deburred.push_str("ij"),
            'ŉ' => deburred.push_str("'n"),
            'ð' | 'đ' => deburred.push('d'),
            'ł' | 'ŀ' => deburred.push('l'),
            'ħ' => deburred.push('h'),
            'ı' => deburred.push('i'),
            'ĸ' => deburred.push('k'),
            'ŧ' => deburred.push('t'),
            'ŋ' => deburred.push('n'),
            'ſ' => deburred.push('s'),
            'ø' => deburred.push('o'),
            '\u{00c0}'..='\u{00d6}' | '\u{00d8}'..='\u{00f6}' | '\u{00f8}'..='\u{017f}' => {
                decompose_canonical(ch, |part| {
                    if part.is_ascii() {
                        deburred.push(part);
                    }
                });
            }
            '\u{0300}'..='\u{036f}' | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}' => {}
            _ => deburred.push(ch),
        }
    }
    let mut result = String::new();
    let mut separator = false;
    for ch in deburred.chars() {
        if ch.is_ascii_alphanumeric() {
            if separator && !result.is_empty() {
                result.push('-');
            }
            result.push(ch);
            separator = false;
        } else {
            separator = true;
        }
    }
    result
}

pub(super) async fn slugify(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    if !identity.is_admin() {
        return forbidden();
    }
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["text"])) else {
        return body_error();
    };
    Html(slug(&body["text"])).into_response()
}

pub(super) fn set_password(user: &mut Value, password: &Value, new_user: bool) -> io::Result<()> {
    let provided = storage::truthy(password);
    let salt = if new_user || provided {
        let mut bytes = [0; 16];
        rand::rand_bytes(&mut bytes).map_err(io::Error::other)?;
        STANDARD.encode(bytes)
    } else {
        String::new()
    };
    let password = if provided {
        password_hash(
            password
                .as_str()
                .ok_or_else(|| io::Error::other("Invalid password type"))?,
            &salt,
        )?
    } else {
        String::new()
    };
    user["salt"] = json!(salt);
    user["password"] = json!(password);
    Ok(())
}

pub(super) async fn create(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    if !identity.is_admin() {
        return forbidden();
    }
    let Some(Json(body)) = body
        .filter(|Json(body)| storage::truthy(&body["handle"]) && storage::truthy(&body["name"]))
    else {
        return body_error();
    };
    let handle = slug(&body["handle"]);
    if handle.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Invalid handle");
    }
    let app = identity.app;
    account_result(
        storage::blocking(move || {
            let _lock = app.accounts.writes.lock().unwrap();
            if get_user(&app.data_root, &handle)?.is_some() {
                return Ok(error(StatusCode::CONFLICT, "User already exists"));
            }
            let mut user = json!({
                "handle": handle, "name": body["name"], "created": now(),
                "admin": storage::truthy(&body["admin"]), "enabled": true,
            });
            set_password(&mut user, &body["password"], true)?;
            let data = app.accounts.data_for(&app.data_root, &handle)?;
            storage::initialize_with_settings(&app.root, &data.profile)?;
            save_user(&app.data_root, &user)?;
            Ok(Json(json!({"handle": handle})).into_response())
        })
        .await,
    )
}

pub(super) fn missing_user() -> Response {
    error(StatusCode::NOT_FOUND, "User not found")
}

pub(super) async fn delete(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    if !identity.is_admin() {
        return forbidden();
    }
    let Some(Json(body)) = body.filter(|Json(body)| {
        body["handle"]
            .as_str()
            .is_some_and(|handle| !handle.is_empty())
    }) else {
        return body_error();
    };
    if identity.is_self(&body) {
        return error(StatusCode::BAD_REQUEST, "Cannot delete yourself");
    }
    if body["handle"] == DEFAULT_HANDLE {
        return error(
            StatusCode::BAD_REQUEST,
            "Sorry, but the default user cannot be deleted. It is required as a fallback.",
        );
    }
    let app = identity.app;
    account_result(
        storage::blocking(move || {
            let _lock = app.accounts.writes.lock().unwrap();
            let handle = body["handle"].as_str().unwrap_or_default();
            let Some(_) = get_user(&app.data_root, handle)? else {
                return Ok(missing_user());
            };
            let user_data = app.accounts.data_for(&app.data_root, handle)?;
            fs::remove_file(datum_path(&app.data_root, &format!("user:{handle}"))?)?;
            let profile = App {
                user_data,
                server: app.server.clone(),
            };
            chat_backups::flush(&profile);
            let _writes = profile.user_data.writes.blocking_lock();
            if storage::truthy(&body["purge"]) {
                match fs::remove_dir_all(&profile.user_data.profile) {
                    Ok(()) => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            app.accounts.data.lock().unwrap().remove(handle);
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

pub(super) async fn enable(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    admin_flag(identity, body, "enabled", true, None).await
}

pub(super) async fn disable(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    admin_flag(
        identity,
        body,
        "enabled",
        false,
        Some("Cannot disable yourself"),
    )
    .await
}

pub(super) async fn promote(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    admin_flag(identity, body, "admin", true, None).await
}

pub(super) async fn demote(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    admin_flag(
        identity,
        body,
        "admin",
        false,
        Some("Cannot demote yourself"),
    )
    .await
}

async fn admin_flag(
    identity: Identity,
    body: Option<Json<Value>>,
    key: &'static str,
    value: bool,
    self_error: Option<&'static str>,
) -> Response {
    if !identity.is_admin() {
        return forbidden();
    }
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["handle"])) else {
        return body_error();
    };
    if let Some(message) = self_error
        && identity.is_self(&body)
    {
        return error(StatusCode::BAD_REQUEST, message);
    }
    edit_user(identity.app, body, move |_, user, _| {
        user[key] = json!(value);
        if key == "enabled" && !value {
            super::end_sessions(user);
        }
        Ok(None)
    })
    .await
}

pub(super) async fn change_name(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(body)) = body
        .filter(|Json(body)| storage::truthy(&body["handle"]) && storage::truthy(&body["name"]))
    else {
        return body_error();
    };
    if !identity.can_edit(&body) {
        return error(StatusCode::FORBIDDEN, "Unauthorized");
    }
    edit_user(identity.app, body, |_, user, body| {
        user["name"] = body["name"].clone();
        Ok(None)
    })
    .await
}

pub(super) async fn change_password(
    Extension(identity): Extension<Identity>,
    Extension(session): Extension<Session>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["handle"])) else {
        return body_error();
    };
    if !identity.can_edit(&body) {
        return error(StatusCode::FORBIDDEN, "Unauthorized");
    }
    let admin = identity.is_admin();
    edit_user(identity.app, body, move |app, user, body| {
        if !storage::truthy(&user["enabled"]) {
            return Ok(Some(error(StatusCode::FORBIDDEN, "User is disabled")));
        }
        if !admin && has_password(user) && !password_matches(user, &body["oldPassword"])? {
            return Ok(Some(error(StatusCode::FORBIDDEN, "Incorrect password")));
        }
        set_password(user, &body["newPassword"], false)?;
        save_user(&app.data_root, user)?;
        if session.read()["handle"] == user["handle"] {
            session.sign_in(user)?;
        }
        Ok(Some(StatusCode::NO_CONTENT.into_response()))
    })
    .await
}

pub(super) async fn change_avatar(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    let Some(Json(body)) = body.filter(|Json(body)| storage::truthy(&body["handle"])) else {
        return body_error();
    };
    if !identity.can_edit(&body) {
        return error(StatusCode::FORBIDDEN, "Unauthorized");
    }
    let Some(avatar) = body["avatar"].as_str() else {
        return status(StatusCode::INTERNAL_SERVER_ERROR);
    };
    if !avatar.is_empty() && !avatar.starts_with("data:image/") {
        return error(StatusCode::BAD_REQUEST, "Invalid data URL");
    }
    edit_user(identity.app, body, |app, _, body| {
        let handle = storage::string_coercion(body.get("handle"));
        write_datum(&app.data_root, &format!("avatar:{handle}"), &body["avatar"])?;
        Ok(Some(StatusCode::NO_CONTENT.into_response()))
    })
    .await
}

async fn edit_user(
    app: AppState,
    body: Value,
    update: impl FnOnce(&App, &mut Value, &Value) -> ApiResult<Option<Response>> + Send + 'static,
) -> Response {
    account_result(
        storage::blocking(move || {
            let _lock = app.accounts.writes.lock().unwrap();
            let handle = storage::string_coercion(body.get("handle"));
            let Some(mut user) = get_user(&app.data_root, &handle)? else {
                return Ok(missing_user());
            };
            if let Some(response) = update(&app, &mut user, &body)? {
                return Ok(response);
            }
            save_user(&app.data_root, &user)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}
