use crate::AppState;
use axum::{
    Router,
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};

// Keep the destinations literal, as in Express res.redirect(308, destination).
const REDIRECTS: &[(&str, &str)] = &[
    ("/createcharacter", "/api/characters/create"),
    ("/renamecharacter", "/api/characters/rename"),
    ("/editcharacter", "/api/characters/edit"),
    ("/editcharacterattribute", "/api/characters/edit-attribute"),
    (
        "/v2/editcharacterattribute",
        "/api/characters/merge-attributes",
    ),
    ("/deletecharacter", "/api/characters/delete"),
    ("/getcharacters", "/api/characters/all"),
    ("/getonecharacter", "/api/characters/get"),
    ("/getallchatsofcharacter", "/api/characters/chats"),
    ("/importcharacter", "/api/characters/import"),
    ("/dupecharacter", "/api/characters/duplicate"),
    ("/exportcharacter", "/api/characters/export"),
    ("/savechat", "/api/chats/save"),
    ("/getchat", "/api/chats/get"),
    ("/renamechat", "/api/chats/rename"),
    ("/delchat", "/api/chats/delete"),
    ("/exportchat", "/api/chats/export"),
    ("/importgroupchat", "/api/chats/group/import"),
    ("/importchat", "/api/chats/import"),
    ("/getgroupchat", "/api/chats/group/get"),
    ("/deletegroupchat", "/api/chats/group/delete"),
    ("/savegroupchat", "/api/chats/group/save"),
    ("/getgroups", "/api/groups/all"),
    ("/creategroup", "/api/groups/create"),
    ("/editgroup", "/api/groups/edit"),
    ("/deletegroup", "/api/groups/delete"),
    ("/getworldinfo", "/api/worldinfo/get"),
    ("/deleteworldinfo", "/api/worldinfo/delete"),
    ("/importworldinfo", "/api/worldinfo/import"),
    ("/editworldinfo", "/api/worldinfo/edit"),
    ("/getstats", "/api/stats/get"),
    ("/recreatestats", "/api/stats/recreate"),
    ("/updatestats", "/api/stats/update"),
    ("/getbackgrounds", "/api/backgrounds/all"),
    ("/delbackground", "/api/backgrounds/delete"),
    ("/renamebackground", "/api/backgrounds/rename"),
    ("/downloadbackground", "/api/backgrounds/upload"),
    ("/savetheme", "/api/themes/save"),
    ("/getuseravatars", "/api/avatars/get"),
    ("/deleteuseravatar", "/api/avatars/delete"),
    ("/uploaduseravatar", "/api/avatars/upload"),
    ("/deletequickreply", "/api/quick-replies/delete"),
    ("/savequickreply", "/api/quick-replies/save"),
    ("/uploadimage", "/api/images/upload"),
    ("/listimgfiles/{folder}", "/api/images/list/:folder"),
    ("/api/content/import", "/api/content/importURL"),
    ("/savemovingui", "/api/moving-ui/save"),
    ("/api/serpapi/search", "/api/search/serpapi"),
    ("/api/serpapi/visit", "/api/search/visit"),
    ("/api/serpapi/transcript", "/api/search/transcript"),
];

pub fn routes() -> Router<AppState> {
    let mut router = Router::new();
    for &(path, destination) in REDIRECTS {
        let handler = any(move |headers: HeaderMap| async move { redirect(&headers, destination) });
        router = router
            .route(path, handler.clone())
            .route(&format!("{path}/"), handler.clone())
            .route(&format!("{path}/{{*tail}}"), handler);
    }
    router
}

fn redirect(headers: &HeaderMap, destination: &'static str) -> Response {
    let accept = headers
        .get(header::ACCEPT)
        .and_then(|s| s.to_str().ok())
        .unwrap_or("*/*");
    let message = format!("Permanent Redirect. Redirecting to {destination}");
    let mut response = StatusCode::PERMANENT_REDIRECT.into_response();
    for item in accept.split(',') {
        match item.split(';').next().unwrap_or_default().trim() {
            "text/html" => {
                response = (
                    StatusCode::PERMANENT_REDIRECT,
                    axum::response::Html(format!("<p>{message}</p>")),
                )
                    .into_response();
                break;
            }
            "text/plain" | "text/*" | "*/*" => {
                response = (StatusCode::PERMANENT_REDIRECT, message).into_response();
                break;
            }
            _ => {}
        }
    }
    response
        .headers_mut()
        .insert(header::LOCATION, destination.parse().unwrap());
    response
        .headers_mut()
        .append(header::VARY, header::HeaderValue::from_static("Accept"));
    response
}
