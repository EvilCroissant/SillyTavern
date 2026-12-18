# `develop` 历史路由盘点

下表记录原始基准的具名路由。`legacy_routes.rs` 保留 50 条 308 跳转。动态注册及通配符的现行行为以 HTTP 测试为准。

对照基准 `5ec19f42faafed4cb439d50d709625eeaa1e880c`

| 方法 | 路径 | Node 来源 | Rust 路由映射 |
| --- | --- | --- | --- |
| `ANY` | `/User%20Avatars/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/api/content/import` | `308 → /api/content/importURL` | `legacy_routes.rs` |
| `ANY` | `/api/serpapi/search` | `308 → /api/search/serpapi` | `legacy_routes.rs` |
| `ANY` | `/api/serpapi/transcript` | `308 → /api/search/transcript` | `legacy_routes.rs` |
| `ANY` | `/api/serpapi/visit` | `308 → /api/search/visit` | `legacy_routes.rs` |
| `ANY` | `/assets/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/backgrounds/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/characters/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/createcharacter` | `308 → /api/characters/create` | `legacy_routes.rs` |
| `ANY` | `/creategroup` | `308 → /api/groups/create` | `legacy_routes.rs` |
| `ANY` | `/delbackground` | `308 → /api/backgrounds/delete` | `legacy_routes.rs` |
| `ANY` | `/delchat` | `308 → /api/chats/delete` | `legacy_routes.rs` |
| `ANY` | `/deletecharacter` | `308 → /api/characters/delete` | `legacy_routes.rs` |
| `ANY` | `/deletegroup` | `308 → /api/groups/delete` | `legacy_routes.rs` |
| `ANY` | `/deletegroupchat` | `308 → /api/chats/group/delete` | `legacy_routes.rs` |
| `ANY` | `/deletequickreply` | `308 → /api/quick-replies/delete` | `legacy_routes.rs` |
| `ANY` | `/deleteuseravatar` | `308 → /api/avatars/delete` | `legacy_routes.rs` |
| `ANY` | `/deleteworldinfo` | `308 → /api/worldinfo/delete` | `legacy_routes.rs` |
| `ANY` | `/downloadbackground` | `308 → /api/backgrounds/upload` | `legacy_routes.rs` |
| `ANY` | `/dupecharacter` | `308 → /api/characters/duplicate` | `legacy_routes.rs` |
| `ANY` | `/editcharacter` | `308 → /api/characters/edit` | `legacy_routes.rs` |
| `ANY` | `/editcharacterattribute` | `308 → /api/characters/edit-attribute` | `legacy_routes.rs` |
| `ANY` | `/editgroup` | `308 → /api/groups/edit` | `legacy_routes.rs` |
| `ANY` | `/editworldinfo` | `308 → /api/worldinfo/edit` | `legacy_routes.rs` |
| `ANY` | `/exportcharacter` | `308 → /api/characters/export` | `legacy_routes.rs` |
| `ANY` | `/exportchat` | `308 → /api/chats/export` | `legacy_routes.rs` |
| `ANY` | `/getallchatsofcharacter` | `308 → /api/characters/chats` | `legacy_routes.rs` |
| `ANY` | `/getbackgrounds` | `308 → /api/backgrounds/all` | `legacy_routes.rs` |
| `ANY` | `/getcharacters` | `308 → /api/characters/all` | `legacy_routes.rs` |
| `ANY` | `/getchat` | `308 → /api/chats/get` | `legacy_routes.rs` |
| `ANY` | `/getgroupchat` | `308 → /api/chats/group/get` | `legacy_routes.rs` |
| `ANY` | `/getgroups` | `308 → /api/groups/all` | `legacy_routes.rs` |
| `ANY` | `/getonecharacter` | `308 → /api/characters/get` | `legacy_routes.rs` |
| `ANY` | `/getstats` | `308 → /api/stats/get` | `legacy_routes.rs` |
| `ANY` | `/getuseravatars` | `308 → /api/avatars/get` | `legacy_routes.rs` |
| `ANY` | `/getworldinfo` | `308 → /api/worldinfo/get` | `legacy_routes.rs` |
| `ANY` | `/importcharacter` | `308 → /api/characters/import` | `legacy_routes.rs` |
| `ANY` | `/importchat` | `308 → /api/chats/import` | `legacy_routes.rs` |
| `ANY` | `/importgroupchat` | `308 → /api/chats/group/import` | `legacy_routes.rs` |
| `ANY` | `/importworldinfo` | `308 → /api/worldinfo/import` | `legacy_routes.rs` |
| `ANY` | `/listimgfiles/:folder` | `308 → /api/images/list/:folder` | `legacy_routes.rs` |
| `ANY` | `/proxy/:url(*)` | `src/server-main.js` | 有同名注册 |
| `ANY` | `/recreatestats` | `308 → /api/stats/recreate` | `legacy_routes.rs` |
| `ANY` | `/renamebackground` | `308 → /api/backgrounds/rename` | `legacy_routes.rs` |
| `ANY` | `/renamecharacter` | `308 → /api/characters/rename` | `legacy_routes.rs` |
| `ANY` | `/renamechat` | `308 → /api/chats/rename` | `legacy_routes.rs` |
| `ANY` | `/savechat` | `308 → /api/chats/save` | `legacy_routes.rs` |
| `ANY` | `/savegroupchat` | `308 → /api/chats/group/save` | `legacy_routes.rs` |
| `ANY` | `/savemovingui` | `308 → /api/moving-ui/save` | `legacy_routes.rs` |
| `ANY` | `/savequickreply` | `308 → /api/quick-replies/save` | `legacy_routes.rs` |
| `ANY` | `/savetheme` | `308 → /api/themes/save` | `legacy_routes.rs` |
| `ANY` | `/scripts/extensions/third-party/*` | `src/users.js` | `extensions/assets.rs` 读取全局与用户扩展 |
| `ANY` | `/updatestats` | `308 → /api/stats/update` | `legacy_routes.rs` |
| `ANY` | `/uploadimage` | `308 → /api/images/upload` | `legacy_routes.rs` |
| `ANY` | `/uploaduseravatar` | `308 → /api/avatars/upload` | `legacy_routes.rs` |
| `ANY` | `/user/files/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/user/images/*` | `src/users.js` | `catalog.rs` 通配资源路径 |
| `ANY` | `/v2/editcharacterattribute` | `308 → /api/characters/merge-attributes` | `legacy_routes.rs` |
| `GET` | `/` | `src/server-main.js` | 有同名注册 |
| `GET` | `/api/data-maid/view` | `src/endpoints/data-maid.js` | 有同名注册 |
| `GET` | `/api/extensions/discover` | `src/endpoints/extensions.js` | 有同名注册 |
| `GET` | `/api/settings/catalog/:collection/status` | `src/endpoints/settings-catalog.js` | 有同名注册 |
| `GET` | `/api/sprites/get` | `src/endpoints/sprites.js` | 有同名注册 |
| `GET` | `/api/users/me` | `src/endpoints/users-private.js` | 有同名注册 |
| `GET` | `/api/worldinfo/get` | `src/endpoints/worldinfo.js` | 有同名注册 |
| `GET` | `/callback/:source?` | `src/server-main.js` | 有同名注册 |
| `GET` | `/csrf-token` | `src/server-main.js` | 有同名注册 |
| `GET` | `/css/user.css` | `src/middleware/userCss.js` | 有同名注册 |
| `GET` | `/lib.js` | `src/middleware/webpack-serve.js` | 有同名注册 |
| `GET` | `/login` | `src/server-main.js` | 有同名注册 |
| `GET` | `/scripts/extensions/third-party/*` | `src/server-main.js` | `extensions/assets.rs` 读取全局与用户扩展 |
| `GET` | `/thumbnail` | `src/endpoints/thumbnails.js` | 有同名注册 |
| `GET` | `/version` | `src/server-main.js` | 有同名注册 |
| `POST` | `/api/anthropic/caption-image` | `src/endpoints/anthropic.js` | 有同名注册 |
| `POST` | `/api/assets/character` | `src/endpoints/assets.js` | 有同名注册 |
| `POST` | `/api/assets/delete` | `src/endpoints/assets.js` | 有同名注册 |
| `POST` | `/api/assets/download` | `src/endpoints/assets.js` | 有同名注册 |
| `POST` | `/api/assets/get` | `src/endpoints/assets.js` | 有同名注册 |
| `POST` | `/api/avatars/delete` | `src/endpoints/avatars.js` | 有同名注册 |
| `POST` | `/api/avatars/get` | `src/endpoints/avatars.js` | 有同名注册 |
| `POST` | `/api/avatars/upload` | `src/endpoints/avatars.js` | 有同名注册 |
| `POST` | `/api/azure/generate` | `src/endpoints/azure.js` | 有同名注册 |
| `POST` | `/api/azure/list` | `src/endpoints/azure.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/bias` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/generate` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/aimlapi` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/chutes` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/electronhub` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/mistral` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/moonshot` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/nanogpt` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/pollinations` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/workers_ai` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/multimodal-models/xai` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/process` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/chat-completions/status` | `src/endpoints/backends/chat-completions.js` | 有同名注册 |
| `POST` | `/api/backends/kobold/embed` | `src/endpoints/backends/kobold.js` | 有同名注册 |
| `POST` | `/api/backends/kobold/generate` | `src/endpoints/backends/kobold.js` | 有同名注册 |
| `POST` | `/api/backends/kobold/status` | `src/endpoints/backends/kobold.js` | 有同名注册 |
| `POST` | `/api/backends/kobold/transcribe-audio` | `src/endpoints/backends/kobold.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/generate` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/llamacpp/props` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/llamacpp/slots` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/ollama/caption-image` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/ollama/download` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/props` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/status` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backends/text-completions/tabby/download` | `src/endpoints/backends/text-completions.js` | 有同名注册 |
| `POST` | `/api/backgrounds/all` | `src/endpoints/backgrounds.js` | 有同名注册 |
| `POST` | `/api/backgrounds/delete` | `src/endpoints/backgrounds.js` | 有同名注册 |
| `POST` | `/api/backgrounds/folders` | `src/endpoints/backgrounds.js` | 有同名注册 |
| `POST` | `/api/backgrounds/rename` | `src/endpoints/backgrounds.js` | 有同名注册 |
| `POST` | `/api/backgrounds/upload` | `src/endpoints/backgrounds.js` | 有同名注册 |
| `POST` | `/api/backups/chat/delete` | `src/endpoints/backups.js` | 有同名注册 |
| `POST` | `/api/backups/chat/download` | `src/endpoints/backups.js` | 有同名注册 |
| `POST` | `/api/backups/chat/get` | `src/endpoints/backups.js` | 有同名注册 |
| `POST` | `/api/characters/all` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/chats` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/create` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/delete` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/duplicate` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/edit` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/edit-attribute` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/edit-avatar` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/export` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/get` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/import` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/merge-attributes` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/characters/rename` | `src/endpoints/characters.js` | 有同名注册 |
| `POST` | `/api/chats/delete` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/export` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/get` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/group/delete` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/group/get` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/group/import` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/group/info` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/group/save` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/import` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/recent` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/rename` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/save` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/chats/search` | `src/endpoints/chats.js` | 有同名注册 |
| `POST` | `/api/content/importURL` | `src/endpoints/content-manager.js` | 有同名注册 |
| `POST` | `/api/content/importUUID` | `src/endpoints/content-manager.js` | 有同名注册 |
| `POST` | `/api/data-maid/delete` | `src/endpoints/data-maid.js` | 有同名注册 |
| `POST` | `/api/data-maid/finalize` | `src/endpoints/data-maid.js` | 有同名注册 |
| `POST` | `/api/data-maid/report` | `src/endpoints/data-maid.js` | 有同名注册 |
| `POST` | `/api/extensions/branches` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/delete` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/install` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/move` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/switch` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/update` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extensions/version` | `src/endpoints/extensions.js` | 有同名注册 |
| `POST` | `/api/extra/caption` | `src/endpoints/caption.js` | 有同名注册 |
| `POST` | `/api/extra/classify` | `src/endpoints/classify.js` | 有同名注册 |
| `POST` | `/api/extra/classify/labels` | `src/endpoints/classify.js` | 有同名注册 |
| `POST` | `/api/files/delete` | `src/endpoints/files.js` | 有同名注册 |
| `POST` | `/api/files/sanitize-filename` | `src/endpoints/files.js` | 有同名注册 |
| `POST` | `/api/files/upload` | `src/endpoints/files.js` | 有同名注册 |
| `POST` | `/api/files/verify` | `src/endpoints/files.js` | 有同名注册 |
| `POST` | `/api/google/caption-image` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/generate-image` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/generate-native-tts` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/generate-video` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/generate-voice` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/list-native-voices` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/google/list-voices` | `src/endpoints/google.js` | 有同名注册 |
| `POST` | `/api/groups/all` | `src/endpoints/groups.js` | 有同名注册 |
| `POST` | `/api/groups/create` | `src/endpoints/groups.js` | 有同名注册 |
| `POST` | `/api/groups/delete` | `src/endpoints/groups.js` | 有同名注册 |
| `POST` | `/api/groups/edit` | `src/endpoints/groups.js` | 有同名注册 |
| `POST` | `/api/horde/cancel-task` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/caption-image` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/generate-image` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/generate-text` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/sd-models` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/sd-samplers` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/status` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/task-status` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/text-models` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/text-workers` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/horde/user-info` | `src/endpoints/horde.js` | 有同名注册 |
| `POST` | `/api/image-metadata` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/all` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/cleanup` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/assign` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/create` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/delete` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/get` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/set-thumbnails` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/unassign` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/image-metadata/folders/update` | `src/endpoints/image-metadata.js` | 有同名注册 |
| `POST` | `/api/images/delete` | `src/endpoints/images.js` | 有同名注册 |
| `POST` | `/api/images/folders` | `src/endpoints/images.js` | 有同名注册 |
| `POST` | `/api/images/list/:folder?` | `src/endpoints/images.js` | `images.rs` 分别注册有、无目录的路径 |
| `POST` | `/api/images/upload` | `src/endpoints/images.js` | 有同名注册 |
| `POST` | `/api/minimax/generate-voice` | `src/endpoints/minimax.js` | 有同名注册 |
| `POST` | `/api/moving-ui/save` | `src/endpoints/moving-ui.js` | 有同名注册 |
| `POST` | `/api/nanogpt/credits` | `src/endpoints/nanogpt.js` | 有同名注册 |
| `POST` | `/api/nanogpt/models/providers` | `src/endpoints/nanogpt.js` | 有同名注册 |
| `POST` | `/api/novelai/generate` | `src/endpoints/novelai.js` | 有同名注册 |
| `POST` | `/api/novelai/generate-image` | `src/endpoints/novelai.js` | 有同名注册 |
| `POST` | `/api/novelai/generate-voice` | `src/endpoints/novelai.js` | 有同名注册 |
| `POST` | `/api/novelai/status` | `src/endpoints/novelai.js` | 有同名注册 |
| `POST` | `/api/openai/caption-image` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/chutes/generate-voice` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/chutes/models/embedding` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/chutes/transcribe-audio` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/custom/generate-voice` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/electronhub/generate-voice` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/electronhub/models` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/generate-image` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/generate-video` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/generate-voice` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/groq/transcribe-audio` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/mistral/transcribe-audio` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/nanogpt/models/embedding` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/siliconflow/models/embedding` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/transcribe-audio` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/workers-ai/models/embedding` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openai/zai/transcribe-audio` | `src/endpoints/openai.js` | 有同名注册 |
| `POST` | `/api/openrouter/credits` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/openrouter/image/generate` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/openrouter/models/embedding` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/openrouter/models/image` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/openrouter/models/multimodal` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/openrouter/models/providers` | `src/endpoints/openrouter.js` | 有同名注册 |
| `POST` | `/api/ping` | `src/server-main.js` | 有同名注册 |
| `POST` | `/api/presets/delete` | `src/endpoints/presets.js` | 有同名注册 |
| `POST` | `/api/presets/restore` | `src/endpoints/presets.js` | 有同名注册 |
| `POST` | `/api/presets/save` | `src/endpoints/presets.js` | 有同名注册 |
| `POST` | `/api/quick-replies/delete` | `src/endpoints/quick-replies.js` | 有同名注册 |
| `POST` | `/api/quick-replies/list` | `src/endpoints/quick-replies.js` | 有同名注册 |
| `POST` | `/api/quick-replies/save` | `src/endpoints/quick-replies.js` | 有同名注册 |
| `POST` | `/api/sd/aimlapi/generate-image` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/aimlapi/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/bfl/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/chutes/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/chutes/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/delete-workflow` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/ping` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/rename-workflow` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/samplers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/save-workflow` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/schedulers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/vaes` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/workflow` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfy/workflows` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfyrunpod/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/comfyrunpod/ping` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/drawthings/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/drawthings/get-model` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/drawthings/get-upscaler` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/drawthings/ping` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/electronhub/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/electronhub/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/electronhub/sizes` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/falai/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/falai/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/get-model` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/huggingface/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/nanogpt/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/nanogpt/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/ping` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/pollinations/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/pollinations/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/samplers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/schedulers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/sd-next/upscalers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/sdcpp/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/sdcpp/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/sdcpp/ping` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/set-model` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/stability/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/together/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/together/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/upscalers` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/vaes` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/workersai/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/workersai/models` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/xai/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/zai/generate` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/sd/zai/generate-video` | `src/endpoints/stable-diffusion.js` | 有同名注册 |
| `POST` | `/api/search/koboldcpp` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/searxng` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/serpapi` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/serper` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/tavily` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/transcript` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/visit` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/search/zai` | `src/endpoints/search.js` | 有同名注册 |
| `POST` | `/api/secrets/delete` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/find` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/read` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/rename` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/rotate` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/settings` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/view` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/secrets/write` | `src/endpoints/secrets.js` | 有同名注册 |
| `POST` | `/api/settings/catalog/:collection/get` | `src/endpoints/settings-catalog.js` | 有同名注册 |
| `POST` | `/api/settings/catalog/:collection/query` | `src/endpoints/settings-catalog.js` | 有同名注册 |
| `POST` | `/api/settings/get` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/settings/get-snapshots` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/settings/load-snapshot` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/settings/make-snapshot` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/settings/restore-snapshot` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/settings/save` | `src/endpoints/settings.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/history` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/history-audio` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/recognize` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/synthesize` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/voice-settings` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/voices` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/elevenlabs/voices/add` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/pollinations/generate` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/pollinations/voices` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/speech/recognize` | `src/endpoints/speech.js` | `local_speech.rs` 注册语音识别 |
| `POST` | `/api/speech/synthesize` | `src/endpoints/speech.js` | 有同名注册 |
| `POST` | `/api/sprites/delete` | `src/endpoints/sprites.js` | 有同名注册 |
| `POST` | `/api/sprites/upload` | `src/endpoints/sprites.js` | 有同名注册 |
| `POST` | `/api/sprites/upload-zip` | `src/endpoints/sprites.js` | 有同名注册 |
| `POST` | `/api/stats/get` | `src/endpoints/stats.js` | 有同名注册 |
| `POST` | `/api/stats/recreate` | `src/endpoints/stats.js` | 有同名注册 |
| `POST` | `/api/stats/update` | `src/endpoints/stats.js` | 有同名注册 |
| `POST` | `/api/themes/delete` | `src/endpoints/themes.js` | 有同名注册 |
| `POST` | `/api/themes/save` | `src/endpoints/themes.js` | 有同名注册 |
| `POST` | `/api/tokenizers/claude/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/claude/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/command-a/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/command-a/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/command-r/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/command-r/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/deepseek/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/deepseek/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/gemma/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/gemma/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/gpt2/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/gpt2/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/jamba/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/jamba/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/llama/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/llama/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/llama3/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/llama3/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/mistral/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/mistral/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nemo/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nemo/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nerdstash/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nerdstash/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nerdstash_v2/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/nerdstash_v2/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/openai/count` | `src/endpoints/tokenizers.js` | 有同名注册 |
| `POST` | `/api/tokenizers/openai/count-batch` | `src/endpoints/tokenizers.js` | 有同名注册 |
| `POST` | `/api/tokenizers/openai/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/openai/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/qwen2/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/qwen2/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/remote/kobold/count` | `src/endpoints/tokenizers.js` | 有同名注册 |
| `POST` | `/api/tokenizers/remote/textgenerationwebui/encode` | `src/endpoints/tokenizers.js` | 有同名注册 |
| `POST` | `/api/tokenizers/yi/decode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/tokenizers/yi/encode` | `src/endpoints/tokenizers.js` | `tokenizers.rs` 按模型分派 |
| `POST` | `/api/translate/bing` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/deepl` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/deeplx` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/google` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/libre` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/lingva` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/onering` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/translate/yandex` | `src/endpoints/translate.js` | `translate.rs` 按服务商注册 |
| `POST` | `/api/users/backup` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/change-avatar` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/change-name` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/change-password` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/create` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/delete` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/demote` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/disable` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/enable` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/get` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/list` | `src/endpoints/users-public.js` | 有同名注册 |
| `POST` | `/api/users/login` | `src/endpoints/users-public.js` | 有同名注册 |
| `POST` | `/api/users/logout` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/promote` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/users/recover-step1` | `src/endpoints/users-public.js` | 有同名注册 |
| `POST` | `/api/users/recover-step2` | `src/endpoints/users-public.js` | 有同名注册 |
| `POST` | `/api/users/reset-settings` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/reset-step1` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/reset-step2` | `src/endpoints/users-private.js` | 有同名注册 |
| `POST` | `/api/users/slugify` | `src/endpoints/users-admin.js` | 有同名注册 |
| `POST` | `/api/vector/delete` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/insert` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/list` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/purge` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/purge-all` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/query` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/vector/query-multi` | `src/endpoints/vectors.js` | 有同名注册 |
| `POST` | `/api/volcengine/generate-voice` | `src/endpoints/volcengine.js` | 有同名注册 |
| `POST` | `/api/worldinfo/delete` | `src/endpoints/worldinfo.js` | 有同名注册 |
| `POST` | `/api/worldinfo/edit` | `src/endpoints/worldinfo.js` | 有同名注册 |
| `POST` | `/api/worldinfo/get` | `src/endpoints/worldinfo.js` | `worldinfo.rs` 共用 GET 与 POST 路径 |
| `POST` | `/api/worldinfo/import` | `src/endpoints/worldinfo.js` | 有同名注册 |
| `POST` | `/api/worldinfo/list` | `src/endpoints/worldinfo.js` | 有同名注册 |
| `POST` | `/api/provider-request/send` | `src/endpoints/provider-request.js` | `provider_request.rs` |
| `POST` | `/api/speech/fish-audio/voices` | `src/endpoints/fish-audio.js` | `fish_audio.rs` |
| `POST` | `/api/speech/fish-audio/synthesize` | `src/endpoints/fish-audio.js` | `fish_audio.rs` |
| `POST` | `/api/sd/custom-openai/models` | `src/endpoints/stable-diffusion.js` | `custom_images.rs` |
| `POST` | `/api/sd/custom-openai/generate` | `src/endpoints/stable-diffusion.js` | `custom_images.rs` |
