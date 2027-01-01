use std::sync::Arc;
use std::time::Duration;
use tauri::State;

use sha2::{Digest, Sha256};

use crate::commands::agent_workspace::{
    collect_installed_local_skills, find_center_match,
};
use crate::core::{
    error::AppError, llm_api, skill_metadata, skill_store::SkillStore, translate_api,
};

/// LLM endpoints tolerate higher rates; stay polite without slowing small
/// batches down.
const SUMMARY_PACING: Duration = Duration::from_millis(400);
/// The instruction behind every default note: a few-word Chinese summary.
const SUMMARY_SYSTEM_PROMPT: &str = "你是中文编辑。把用户给出的 AI 编程技能简介概括成不超过 12 个字的中文短语，直接输出概括内容：不要句号或结尾标点、不要引号、不要任何解释或前缀。";

/// Fetch the Baidu credentials from settings, or fail with the sentinel the
/// frontend maps to a "not configured" hint.
fn baidu_credentials(store: &SkillStore) -> Result<(String, String), AppError> {
    let app_id = store
        .get_setting("baidu_app_id")
        .map_err(AppError::db)?
        .unwrap_or_default();
    let api_key = store
        .get_setting("baidu_api_key")
        .map_err(AppError::db)?
        .unwrap_or_default();
    if app_id.trim().is_empty() || api_key.trim().is_empty() {
        return Err(AppError::invalid_input(
            "Baidu Translate API is not configured. Set the APP ID and key in Settings.",
        ));
    }
    Ok((app_id.trim().to_string(), api_key.trim().to_string()))
}

/// (base_url, api_key, model) for the summarization LLM, or the invalid-input
/// sentinel the frontend maps to a "configure the LLM" hint.
fn llm_credentials(store: &SkillStore) -> Result<(String, String, String), AppError> {
    let base_url = store
        .get_setting("llm_base_url")
        .map_err(AppError::db)?
        .unwrap_or_default();
    let api_key = store
        .get_setting("llm_api_key")
        .map_err(AppError::db)?
        .unwrap_or_default();
    let model = store
        .get_setting("llm_model")
        .map_err(AppError::db)?
        .unwrap_or_default();
    if base_url.trim().is_empty() || api_key.trim().is_empty() || model.trim().is_empty() {
        return Err(AppError::invalid_input(
            "LLM API is not configured. Set the base URL, API key and model in Settings.",
        ));
    }
    Ok((
        base_url.trim().to_string(),
        api_key.trim().to_string(),
        model.trim().to_string(),
    ))
}

/// The description a card would show: SKILL.md frontmatter wins, DB fallback.
fn display_description(central_path: &str, fallback: Option<&str>) -> Option<String> {
    skill_metadata::parse_skill_md(std::path::Path::new(central_path))
        .description
        .or_else(|| fallback.map(|s| s.to_string()))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Cache key scoped by target language so future target languages never collide.
fn translation_cache_key(to: &str, text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(to.as_bytes());
    hasher.update(b"\0");
    hasher.update(text.as_bytes());
    hex::encode(hasher.finalize())
}

/// Legacy cache key (raw text SHA-256) kept for read fallback.
fn legacy_translation_cache_key(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

/// Translate a skill's English description / document into Chinese through the
/// Baidu Translate API configured in Settings. Results are cached by the
/// SHA-256 of `(target_lang, source_text)`: repeated clicks on unchanged
/// content are free and instant, and any content update produces a new hash
/// (and a fresh translation). The free tier is paced at one request per second
/// inside [`translate_api`], so this runs on the blocking pool like every
/// other network command.
#[tauri::command]
pub async fn translate_text(
    text: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<String, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let source_hash = translation_cache_key("zh", &text);
        if let Ok(Some(cached)) = store.get_cached_translation(&source_hash) {
            return Ok(cached);
        }
        let legacy_hash = legacy_translation_cache_key(&text);
        if let Ok(Some(cached)) = store.get_cached_translation(&legacy_hash) {
            return Ok(cached);
        }
        let (app_id, api_key) = baidu_credentials(&store)?;
        let translated = translate_api::translate_text(&text, "auto", "zh", &app_id, &api_key)
            .map_err(AppError::network)?;
        store
            .save_cached_translation(&source_hash, &translated)
            .map_err(AppError::db)?;
        Ok(translated)
    })
    .await?
}

/// The cached Chinese translation for a piece of source text, if one exists.
/// Lets the detail views show previously translated content in Chinese by
/// default without touching the API.
#[tauri::command]
pub async fn get_cached_translation(
    text: String,
    store: State<'_, Arc<SkillStore>>,
) -> Result<Option<String>, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let source_hash = translation_cache_key("zh", &text);
        if let Some(cached) = store.get_cached_translation(&source_hash).map_err(AppError::db)? {
            return Ok(Some(cached));
        }
        let legacy_hash = legacy_translation_cache_key(&text);
        store.get_cached_translation(&legacy_hash).map_err(AppError::db)
    })
    .await?
}

/// Default notes for every skill that has none, across the whole app:
/// the LLM compresses each skill's description into a short Chinese phrase
/// the user can edit afterwards. Covers the central library AND every
/// enabled+installed agent's local skills; returns how many got a note.
#[tauri::command]
pub async fn generate_missing_notes(
    store: State<'_, Arc<SkillStore>>,
) -> Result<usize, AppError> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (base_url, api_key, model) = llm_credentials(&store)?;
        let proxy_url = store.proxy_url();
        let client = llm_api::build_client(&base_url, proxy_url.as_deref(), 30)
            .map_err(AppError::network)?;

        let summarize = |description: &str| -> Result<String, AppError> {
            let mut last_err = None;
            for attempt in 1..=3u64 {
                match llm_api::chat_completion_with_client(
                    &client,
                    &base_url,
                    &api_key,
                    &model,
                    SUMMARY_SYSTEM_PROMPT,
                    description,
                    60,
                ) {
                    Ok(summary) => return Ok(summary),
                    Err(err) => {
                        let msg = err.to_string();
                        if msg.contains("HTTP 429") && attempt < 3 {
                            std::thread::sleep(Duration::from_millis(1500 * attempt));
                            last_err = Some(err);
                            continue;
                        }
                        return Err(AppError::network(err));
                    }
                }
            }
            Err(AppError::network(
                last_err.unwrap_or_else(|| anyhow::anyhow!("LLM request failed")),
            ))
        };

        let mut generated = 0usize;
        let mut first_error: Option<AppError> = None;
        let mut first_request = true;
        let pace = |first: &mut bool| {
            if !*first {
                std::thread::sleep(SUMMARY_PACING);
            }
            *first = false;
        };

        // ── Library skills ──
        let existing = store.get_notes_map().map_err(AppError::db)?;
        for skill in store.get_all_skills().map_err(AppError::db)? {
            if existing.contains_key(&skill.id) {
                continue;
            }
            let Some(description) = display_description(&skill.central_path, skill.description.as_deref())
            else {
                continue;
            };
            pace(&mut first_request);
            match summarize(&description) {
                Ok(summary) => {
                    store
                        .set_note_for_skill(&skill.id, &summary)
                        .map_err(AppError::db)?;
                    generated += 1;
                }
                Err(err) => {
                    log::warn!("Failed to generate note for '{}': {}", skill.name, err);
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        // ── Agent-local skills (center-matched ones were just covered) ──
        let all_managed = store.get_all_skills().map_err(AppError::db)?;
        let all_targets = store.get_all_targets().map_err(AppError::db)?;
        for (adapter, skills) in collect_installed_local_skills(&store) {
            let local_notes = store.get_local_notes_map(&adapter.key).map_err(AppError::db)?;
            for skill in skills {
                if local_notes.contains_key(&skill.relative_path) {
                    continue;
                }
                // A synced copy shows the central note — the library pass
                // above just generated it if it was missing.
                if find_center_match(&skill, &all_managed, &all_targets).is_some() {
                    continue;
                }
                let Some(description) = skill.description.clone().filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };
                pace(&mut first_request);
                match summarize(&description) {
                    Ok(summary) => {
                        store
                            .set_local_skill_notes(&adapter.key, &skill.relative_path, Some(&summary))
                            .map_err(AppError::db)?;
                        generated += 1;
                    }
                    Err(err) => {
                        log::warn!(
                            "Failed to generate local note for '{}/{}': {}",
                            adapter.key,
                            skill.relative_path,
                            err
                        );
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                }
            }
        }

        if generated == 0 {
            if let Some(err) = first_error {
                return Err(err);
            }
        }

        Ok(generated)
    })
    .await?
}
