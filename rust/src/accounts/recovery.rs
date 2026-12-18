use std::{
    collections::HashMap,
    fs, io,
    sync::Mutex,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, RequestExt,
    extract::{Request, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use openssl::rand;
use serde_json::Value;

use super::{
    AppState, Identity, Limiter, Session, account_result, admin, body_error, error, get_user,
    has_password, password_matches, rate_limited, save_user,
};
use crate::{catalog, chat_backups, storage};

pub(super) struct Recovery {
    limiter: Limiter,
    codes: Mutex<HashMap<String, (String, Instant)>>,
}

impl Recovery {
    pub(super) fn new(limit: f64) -> Self {
        Self {
            limiter: Limiter::new(limit, 300),
            codes: Mutex::default(),
        }
    }

    fn issue(&self, user: &Value, label: &str) -> io::Result<()> {
        let mut code = String::with_capacity(6);
        while code.len() < 6 {
            let mut bytes = [0; 6];
            rand::rand_bytes(&mut bytes).map_err(io::Error::other)?;
            for byte in bytes.into_iter().filter(|byte| *byte < 250) {
                code.push(char::from(b'0' + byte % 10));
                if code.len() == 6 {
                    break;
                }
            }
        }
        let handle = user["handle"]
            .as_str()
            .ok_or_else(|| io::Error::other("Missing user handle"))?;
        println!(
            "\n{}, your {label} code is: {code}\n",
            storage::string_coercion(user.get("name"))
        );
        let now = Instant::now();
        let mut codes = self.codes.lock().unwrap();
        codes.retain(|_, (_, expires)| *expires > now);
        codes.insert(handle.to_owned(), (code, now + Duration::from_secs(300)));
        Ok(())
    }

    fn verify(&self, handle: &str, code: &Value) -> bool {
        self.codes
            .lock()
            .unwrap()
            .get(handle)
            .is_some_and(|(issued, expires)| {
                *expires > Instant::now()
                    && code.as_str().is_some_and(|candidate| {
                        issued.len() == candidate.len()
                            && openssl::memcmp::eq(issued.as_bytes(), candidate.as_bytes())
                    })
            })
    }

    fn consume_code(&self, handle: &str, ip: &str) {
        self.codes.lock().unwrap().remove(handle);
        self.limiter.clear(ip);
    }
}

fn throttled(seconds: u64) -> Response {
    rate_limited(
        seconds,
        "Too many attempts. Try again later or contact your admin.",
    )
}

pub(super) async fn recover_start(State(app): State<AppState>, request: Request) -> Response {
    let ip = app.admission.rate_key(&request);
    let Ok(Json(body)) = request.extract::<Json<Value>, _>().await else {
        return body_error();
    };
    if !storage::truthy(&body["handle"]) {
        return body_error();
    }
    if let Err(seconds) = app.accounts.recover.limiter.consume(&ip) {
        return throttled(seconds);
    }
    account_result(
        storage::blocking(move || {
            let _write = app.accounts.writes.lock().unwrap();
            let handle = storage::string_coercion(body.get("handle"));
            let Some(user) = get_user(&app.data_root, &handle)? else {
                return Ok(admin::missing_user());
            };
            if !storage::truthy(&user["enabled"]) {
                return Ok(error(StatusCode::FORBIDDEN, "User is disabled"));
            }
            app.accounts.recover.issue(&user, "password recovery")?;
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

pub(super) async fn recover_finish(
    State(app): State<AppState>,
    Extension(session): Extension<Session>,
    request: Request,
) -> Response {
    let ip = app.admission.rate_key(&request);
    let Ok(Json(body)) = request.extract::<Json<Value>, _>().await else {
        return body_error();
    };
    if !storage::truthy(&body["handle"]) || !storage::truthy(&body["code"]) {
        return body_error();
    }
    account_result(
        storage::blocking(move || {
            let _write = app.accounts.writes.lock().unwrap();
            let recovery = &app.accounts.recover;
            if let Some(seconds) = recovery.limiter.blocked(&ip) {
                return Ok(throttled(seconds));
            }
            let handle = storage::string_coercion(body.get("handle"));
            let Some(mut user) = get_user(&app.data_root, &handle)? else {
                return Ok(admin::missing_user());
            };
            if !storage::truthy(&user["enabled"]) {
                return Ok(error(StatusCode::FORBIDDEN, "User is disabled"));
            }
            if !recovery.verify(&handle, &body["code"]) {
                return Ok(recovery.limiter.consume(&ip).map_or_else(throttled, |()| {
                    error(StatusCode::FORBIDDEN, "Incorrect code")
                }));
            }
            admin::set_password(&mut user, &body["newPassword"], false)?;
            save_user(&app.data_root, &user)?;
            if session.read()["handle"] == user["handle"] {
                session.sign_in(&user)?;
            }
            recovery.consume_code(&handle, &ip);
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

pub(super) async fn reset_start(
    Extension(identity): Extension<Identity>,
    request: Request,
) -> Response {
    let ip = identity.app.admission.rate_key(&request);
    account_result(
        storage::blocking(move || {
            let app = &identity.app;
            let _write = app.accounts.writes.lock().unwrap();
            let reset = &app.accounts.reset;
            if let Some(seconds) = reset.limiter.blocked(&ip) {
                return Ok(throttled(seconds));
            }
            reset.issue(&identity.user, "account reset")?;
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

pub(super) async fn reset_finish(
    Extension(identity): Extension<Identity>,
    request: Request,
) -> Response {
    let ip = identity.app.admission.rate_key(&request);
    let Ok(Json(body)) = request.extract::<Json<Value>, _>().await else {
        return body_error();
    };
    if !storage::truthy(&body["code"]) {
        return body_error();
    }
    account_result(
        storage::blocking(move || {
            let app = identity.app;
            let _account = app.accounts.writes.lock().unwrap();
            if has_password(&identity.user) && !password_matches(&identity.user, &body["password"])?
            {
                return Ok(error(StatusCode::BAD_REQUEST, "Incorrect password"));
            }
            let reset = &app.accounts.reset;
            if let Some(seconds) = reset.limiter.blocked(&ip) {
                return Ok(throttled(seconds));
            }
            let data = &app.user_data;
            if !reset.verify(&data.handle, &body["code"]) {
                return Ok(reset.limiter.consume(&ip).map_or_else(throttled, |()| {
                    error(StatusCode::BAD_REQUEST, "Incorrect code")
                }));
            }
            let _writes = data.writes.blocking_lock();
            *data.settings_autosave.lock().unwrap() = Default::default();
            *data.previews.blocking_lock() = Default::default();
            chat_backups::discard(&app);
            match fs::remove_dir_all(&data.profile) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            storage::create_profile_directories(&data.profile)?;
            if !catalog::config_bool(&app.config, "skipContentCheck", false) {
                storage::initialize(&app.root, &data.profile)?;
            }
            reset.consume_code(&data.handle, &ip);
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}

pub(super) async fn reset_settings(
    Extension(identity): Extension<Identity>,
    body: Option<Json<Value>>,
) -> Response {
    let body = body.map_or(Value::Null, |Json(body)| body);
    account_result(
        storage::blocking(move || {
            if has_password(&identity.user) && !password_matches(&identity.user, &body["password"])?
            {
                return Ok(error(StatusCode::FORBIDDEN, "Incorrect password"));
            }
            let app = identity.app;
            let data = &app.user_data;
            let _writes = data.writes.blocking_lock();
            let path = storage::path(&data.profile, &["settings.json"])?;
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            storage::initialize_with_settings(&app.root, &data.profile)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        })
        .await,
    )
}
