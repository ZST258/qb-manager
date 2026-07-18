use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use tracing::warn;
use uuid::Uuid;

use crate::config::Config;
use crate::dead::now_unix;
use crate::library::{
    is_incomplete_archive_name, path_has_incomplete_archive_component, CatalogStore,
    LibraryCatalog, LibraryKind,
};
use crate::notify::{CallbackAction, Notifier};
use crate::qb::QbClient;
use crate::search::{
    parse_search_request, search_cached_libraries, search_library, search_managed_qb, SearchHit,
    SearchRequest, SearchSource,
};
use crate::state::{StateStore, TelegramProposal};
use crate::telegram_ui::{self, CardField};
use crate::torrent_control::{
    execute, managed_torrents, resolve_managed, TorrentCommand, TorrentRole,
};

const READ_PAGE_SIZE: usize = 6;
const READ_SESSION_TTL_SECS: i64 = 10 * 60;
const MAX_READ_SESSIONS: usize = 256;
const MAX_SEARCH_RESULTS: usize = 600;
const LIST_SECTION_DIVIDER: &str = "<code>────────────</code>";

#[derive(Debug, Clone, Copy)]
enum ListContext<'a> {
    Keyword(&'a str),
    Library(&'a str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadSessionKind {
    Find { query: String },
    Libraries,
    LibraryContents { library_id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReadSession {
    chat_id: i64,
    user_id: i64,
    created_at: i64,
    expires_at: i64,
    kind: ReadSessionKind,
}

#[derive(Debug, Default)]
struct ReadSessionStore {
    sessions: HashMap<String, ReadSession>,
}

impl ReadSessionStore {
    fn insert(&mut self, chat_id: i64, user_id: i64, kind: ReadSessionKind, now: i64) -> String {
        self.sessions.retain(|_, session| session.expires_at > now);
        while self.sessions.len() >= MAX_READ_SESSIONS {
            let oldest = self
                .sessions
                .iter()
                .min_by(|(left_token, left), (right_token, right)| {
                    left.created_at
                        .cmp(&right.created_at)
                        .then_with(|| left_token.cmp(right_token))
                })
                .map(|(token, _)| token.clone());
            let Some(oldest) = oldest else {
                break;
            };
            self.sessions.remove(&oldest);
        }
        let token = loop {
            let value = Uuid::new_v4().simple().to_string();
            let candidate = value[..16].to_string();
            if !self.sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        self.sessions.insert(
            token.clone(),
            ReadSession {
                chat_id,
                user_id,
                created_at: now,
                expires_at: now.saturating_add(READ_SESSION_TTL_SECS),
                kind,
            },
        );
        token
    }

    fn get(&mut self, token: &str, chat_id: i64, user_id: i64, now: i64) -> Option<ReadSession> {
        self.sessions.retain(|_, session| session.expires_at > now);
        self.sessions
            .get(token)
            .filter(|session| session.chat_id == chat_id && session.user_id == user_id)
            .cloned()
    }
}

static READ_SESSIONS: OnceLock<Mutex<ReadSessionStore>> = OnceLock::new();

fn create_read_session(chat_id: i64, user_id: i64, kind: ReadSessionKind) -> String {
    let sessions = READ_SESSIONS.get_or_init(|| Mutex::new(ReadSessionStore::default()));
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(chat_id, user_id, kind, now_unix())
}

fn read_session(token: &str, chat_id: i64, user_id: i64) -> Option<ReadSession> {
    let sessions = READ_SESSIONS.get_or_init(|| Mutex::new(ReadSessionStore::default()));
    sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(token, chat_id, user_id, now_unix())
}

// Same-scope includes keep callback routing, authorization, and proposal state
// transitions byte-for-byte intact while separating them from view rendering.
include!("telegram_management/router.rs");
include!("telegram_management/proposals.rs");
include!("telegram_management/views.rs");
include!("telegram_management/input.rs");

#[cfg(test)]
include!("telegram_management_tests.rs");
