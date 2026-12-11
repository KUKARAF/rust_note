//! Kanban board: the swimlane/transition graph loaded from
//! `config/kanban.yaml`, plus a typed view over a ticket note's flat
//! frontmatter.
//!
//! A kanban ticket is one git-backed markdown note — **any** note, not one
//! confined to a directory — that carries `kanban_stage` frontmatter. Like
//! [`crate::stats`]/[`crate::tasks`] and the removed `leads.rs` (the direct
//! style precedent for this module: `git show 05dd83d^:crates/core/src/leads.rs`),
//! [`KanbanTicket::from_frontmatter`] is a never-panic, best-effort parser:
//! every field except `kanban_stage` degrades to `None`/a default rather than
//! erroring, and `kanban_stage` absent/empty just means "this note isn't a
//! ticket" (`None`), not an error.
//!
//! `config/kanban.yaml` is a different animal: it configures the *app* (the
//! swimlane set and the legal stage-to-stage flow), not a note, so it is
//! parsed with `serde_yaml` — the first use of real YAML in this codebase —
//! rather than the intentionally-flat [`crate::frontmatter::Frontmatter`]
//! parser. See `docs/kanban.md` for the full data contract.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::frontmatter::Frontmatter;

/// Who is performing a kanban action. Drives the `editable_by` check on
/// [`Transition`]s — this is the entire enforcement mechanism for "only a
/// human can unblock a ticket" (see `docs/kanban.md`'s "No doomlooping"
/// note): it falls out of the shipped config rather than being hardcoded
/// here. Serialized/deserialized lowercase (`"human"` / `"ai"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Actor {
    Human,
    Ai,
}

/// One column of the board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Swimlane {
    pub id: String,
    pub name: String,
    /// `{{var}}`-templated instructions for whoever is working a ticket
    /// currently in this stage; rendered per-ticket by [`render_description`].
    #[serde(default)]
    pub description: String,
}

/// One legal stage-to-stage edge, and who ([`Actor`]s) may take it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transition {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub editable_by: Vec<Actor>,
}

/// The whole static kanban config: swimlanes (board columns, in declared
/// order) and the legal transition graph between them. Loaded once at server
/// startup from `config/kanban.yaml`; never mutated at runtime.
///
/// `Default` yields an empty config (no swimlanes, no transitions) — used
/// when the config file is missing, so the feature degrades to inert rather
/// than refusing to boot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KanbanConfig {
    #[serde(default)]
    pub swimlanes: Vec<Swimlane>,
    #[serde(default)]
    pub transitions: Vec<Transition>,
}

impl KanbanConfig {
    /// Parse `config/kanban.yaml`'s contents. The only error path here is
    /// genuinely malformed YAML/shape — once parsed, every other method on
    /// this type is total (never panics, never errors).
    pub fn parse(yaml: &str) -> anyhow::Result<Self> {
        let config: Self = serde_yaml::from_str(yaml)?;
        Ok(config)
    }

    /// Look up a swimlane by id.
    pub fn swimlane(&self, id: &str) -> Option<&Swimlane> {
        self.swimlanes.iter().find(|s| s.id == id)
    }

    /// Every stage `actor` may legally move a ticket to, starting from
    /// `from`, per the transition graph. Empty if `from` has no outgoing
    /// transitions at all, or none are editable by `actor`.
    pub fn legal_next_stages(&self, from: &str, actor: Actor) -> Vec<&str> {
        self.transitions
            .iter()
            .filter(|t| t.from == from && t.editable_by.contains(&actor))
            .map(|t| t.to.as_str())
            .collect()
    }

    /// Whether `actor` may move a ticket from `from` directly to `to`.
    pub fn can_transition(&self, from: &str, to: &str, actor: Actor) -> bool {
        self.transitions
            .iter()
            .any(|t| t.from == from && t.to == to && t.editable_by.contains(&actor))
    }
}

/// Plain `{{var}}` substitution against `vars` — no templating engine, no
/// escaping, no nested expressions. A `{{var}}` whose name isn't a key in
/// `vars` substitutes to `""`. An unterminated `{{` (missing closing `}}`)
/// is pushed through verbatim rather than silently eaten, so malformed
/// config text is visible rather than vanishing.
pub fn render_description(template: &str, vars: &HashMap<&str, &str>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after.find("}}") {
            Some(end) => {
                let var = after[..end].trim();
                out.push_str(vars.get(var).copied().unwrap_or(""));
                rest = &after[end + 2..];
            }
            None => {
                out.push_str(&rest[start..]);
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// A ticket's scheduling priority (`kanban_priority`), orthogonal to the
/// `urgent` force-trigger flag. Serialized/deserialized lowercase
/// (`"low"` / `"medium"` / `"high"`); missing/invalid frontmatter values
/// degrade to [`Self::Medium`] via [`Self::parse`], never error.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Priority {
    Low,
    #[default]
    Medium,
    High,
}

impl Priority {
    /// The lowercase string stored in `kanban_priority` / rendered for the
    /// `{{priority}}` template var.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }

    /// Case-insensitive, trimmed parse; anything unrecognized (including
    /// empty input) is [`Self::Medium`].
    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Self::Low,
            "high" => Self::High,
            _ => Self::Medium,
        }
    }
}

/// One entry in a ticket's append-only `kanban_stage_history`: the stage
/// moved *to*, who moved it, and when. Stored on-disk as
/// `"<stage>@<actor>@<rfc3339>"` inside the comma-list `kanban_stage_history`
/// key (mirrors the removed `leads.rs`'s `stage_history` convention, plus the
/// actor).
pub type StageHistoryEntry = (String, String, OffsetDateTime);

/// A typed kanban ticket parsed from a note's frontmatter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KanbanTicket {
    /// Note id, e.g. `kanban/fix-login-bug` or `diary/2026-12-05` (a ticket
    /// is not confined to any directory).
    pub id: String,
    /// `kanban_stage` — presence of this field (non-empty) is what makes a
    /// note a ticket at all; see [`Self::from_frontmatter`].
    pub stage: String,
    pub title: Option<String>,
    pub repo: Option<String>,
    pub blocked_reason: Option<String>,
    pub urgent: bool,
    /// `kanban_priority` — orthogonal to `urgent`; defaults to
    /// [`Priority::Medium`] when missing/invalid.
    pub priority: Priority,
    pub trigger_on_quota: bool,
    pub last_actor: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub updated_at: Option<OffsetDateTime>,
    /// Parsed from the `kanban_stage_history` comma-list, file order
    /// preserved. Malformed entries are dropped, not errored on.
    pub stage_history: Vec<StageHistoryEntry>,
}

impl KanbanTicket {
    /// Build a typed ticket from a note `id` and its parsed [`Frontmatter`].
    ///
    /// Returns `None` only when the note isn't a ticket: `kanban_stage` is
    /// missing or blank. Every other field is best-effort and never errors.
    pub fn from_frontmatter(id: &str, fm: &Frontmatter) -> Option<Self> {
        let stage = fm
            .get("kanban_stage")
            .map(str::trim)
            .filter(|s| !s.is_empty())?
            .to_string();

        Some(Self {
            id: id.to_string(),
            stage,
            title: opt_string(fm, "kanban_title"),
            repo: opt_string(fm, "kanban_repo"),
            blocked_reason: opt_string(fm, "kanban_blocked_reason"),
            urgent: parse_bool(fm.get("kanban_urgent")),
            priority: fm
                .get("kanban_priority")
                .map(Priority::parse)
                .unwrap_or_default(),
            trigger_on_quota: parse_bool(fm.get("kanban_trigger_on_quota")),
            last_actor: opt_string(fm, "kanban_last_actor"),
            updated_at: fm.get("kanban_updated_at").and_then(parse_rfc3339),
            stage_history: fm
                .get("kanban_stage_history")
                .map(parse_stage_history)
                .unwrap_or_default(),
        })
    }

    /// Render this ticket's current swimlane's `description` template against
    /// its own fields (`title`, `repo`, `blocked_reason`, `stage`, `id`,
    /// `urgent`, `priority`, `trigger_on_quota`), per `docs/kanban.md`. `None`
    /// if `config` has no swimlane matching [`Self::stage`].
    pub fn render_stage_description(&self, config: &KanbanConfig) -> Option<String> {
        let swimlane = config.swimlane(&self.stage)?;
        let urgent = self.urgent.to_string();
        let trigger_on_quota = self.trigger_on_quota.to_string();
        let mut vars: HashMap<&str, &str> = HashMap::new();
        vars.insert("id", &self.id);
        vars.insert("stage", &self.stage);
        vars.insert("urgent", &urgent);
        vars.insert("priority", self.priority.as_str());
        vars.insert("trigger_on_quota", &trigger_on_quota);
        if let Some(title) = &self.title {
            vars.insert("title", title);
        }
        if let Some(repo) = &self.repo {
            vars.insert("repo", repo);
        }
        if let Some(reason) = &self.blocked_reason {
            vars.insert("blocked_reason", reason);
        }
        Some(render_description(&swimlane.description, &vars))
    }
}

/// A trimmed, non-empty frontmatter value, or `None`.
fn opt_string(fm: &Frontmatter, key: &str) -> Option<String> {
    fm.get(key)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// `"true"` (case-insensitive, trimmed) is true; everything else (including
/// absence/malformed input) is false.
fn parse_bool(raw: Option<&str>) -> bool {
    raw.map(|s| s.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(false)
}

/// Split a comma-list value: trimmed, empties dropped.
fn split_list(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Parse an RFC3339 timestamp; malformed input yields `None`.
fn parse_rfc3339(raw: &str) -> Option<OffsetDateTime> {
    OffsetDateTime::parse(raw.trim(), &Rfc3339).ok()
}

/// Parse the `kanban_stage_history` comma-list into ordered
/// [`StageHistoryEntry`]s. Each element is `"<stage>@<actor>@<rfc3339>"`,
/// split on the LAST `@` for the timestamp (so stage/actor can't themselves
/// contain `@`... they're not expected to, but this mirrors `leads.rs`'s
/// robustness), then on the first remaining `@` for stage vs actor. Entries
/// with an empty stage/actor or an unparseable timestamp are dropped; file
/// order is preserved.
fn parse_stage_history(raw: &str) -> Vec<StageHistoryEntry> {
    split_list(raw)
        .into_iter()
        .filter_map(|entry| {
            let (rest, ts) = entry.rsplit_once('@')?;
            let (stage, actor) = rest.split_once('@')?;
            let stage = stage.trim();
            let actor = actor.trim();
            if stage.is_empty() || actor.is_empty() {
                return None;
            }
            let at = parse_rfc3339(ts)?;
            Some((stage.to_string(), actor.to_string(), at))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exact config shipped at `config/kanban.yaml` (see `docs/kanban.md`'s
    /// "config/kanban.yaml shape" section) — kept here as a literal so a
    /// regression in either the shipped file or this parser is caught.
    const SHIPPED_YAML: &str = r#"
swimlanes:
  - id: inbox
    name: Inbox
    description: >
      Raw capture. {{title}} hasn't been scoped yet — read any linked notes
      before touching anything.
  - id: planning
    name: Planning
    description: >
      Figure out what repo(s) this touches ({{repo}}) and what extra info is
      needed before starting. Move to blocked if you need something from a
      human; move back here once unblocked.
  - id: doing
    name: Doing
    description: >
      Actively working. Append short status lines as you go — one or two
      sentences, no essays.
  - id: blocked
    name: Blocked
    description: >
      Stalled on {{blocked_reason}}. Only a human can move this out of blocked.
  - id: review
    name: Review
    description: Work is done; a human is checking it.
  - id: done
    name: Done
    description: Closed out.

transitions:
  - { from: inbox,    to: planning, editable_by: [human, ai] }
  - { from: planning, to: blocked,  editable_by: [human, ai] }
  - { from: blocked,  to: planning, editable_by: [human] }
  - { from: planning, to: doing,    editable_by: [human, ai] }
  - { from: doing,    to: blocked,  editable_by: [human, ai] }
  - { from: blocked,  to: doing,    editable_by: [human] }
  - { from: doing,    to: review,   editable_by: [human, ai] }
  - { from: review,   to: doing,    editable_by: [human] }
  - { from: review,   to: planning, editable_by: [human] }
  - { from: review,   to: done,     editable_by: [human] }
"#;

    #[test]
    fn parses_the_shipped_config() {
        let config = KanbanConfig::parse(SHIPPED_YAML).expect("shipped config must parse");
        assert_eq!(config.swimlanes.len(), 6);
        assert_eq!(config.transitions.len(), 10);
        let ids: Vec<&str> = config.swimlanes.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["inbox", "planning", "doing", "blocked", "review", "done"]
        );
    }

    #[test]
    fn empty_config_parses_as_default() {
        let config = KanbanConfig::parse("swimlanes: []\ntransitions: []\n").unwrap();
        assert!(config.swimlanes.is_empty());
        assert!(config.transitions.is_empty());
        assert_eq!(config, KanbanConfig::default());
    }

    #[test]
    fn malformed_yaml_is_an_error() {
        assert!(KanbanConfig::parse("not: [valid, yaml:::").is_err());
    }

    #[test]
    fn legal_next_stages_respects_actor() {
        let config = KanbanConfig::parse(SHIPPED_YAML).unwrap();
        let mut ai_from_doing = config.legal_next_stages("doing", Actor::Ai);
        ai_from_doing.sort_unstable();
        assert_eq!(ai_from_doing, vec!["blocked", "review"]);

        // Blocked -> anything is human-only: AI has no legal next stage from
        // blocked at all ("no doomlooping" falls out of the config, not
        // hardcoded Rust).
        assert!(config.legal_next_stages("blocked", Actor::Ai).is_empty());
        assert_eq!(
            config.legal_next_stages("blocked", Actor::Human),
            vec!["planning", "doing"]
        );

        // review -> done is human-only.
        assert!(!config.can_transition("review", "done", Actor::Ai));
        assert!(config.can_transition("review", "done", Actor::Human));
        assert!(config.can_transition("doing", "review", Actor::Ai));
    }

    #[test]
    fn can_transition_false_for_unknown_edge() {
        let config = KanbanConfig::parse(SHIPPED_YAML).unwrap();
        assert!(!config.can_transition("inbox", "done", Actor::Human));
        assert!(!config.can_transition("nope", "planning", Actor::Human));
    }

    #[test]
    fn render_description_substitutes_known_vars_and_blanks_unknown() {
        let mut vars = HashMap::new();
        vars.insert("title", "Fix login bug");
        vars.insert("repo", "rust_note");
        let out = render_description("{{title}} touches {{repo}} but not {{missing}}.", &vars);
        assert_eq!(out, "Fix login bug touches rust_note but not .");
    }

    #[test]
    fn render_description_handles_no_vars_and_unterminated_braces() {
        assert_eq!(
            render_description("plain text", &HashMap::new()),
            "plain text"
        );
        // Unterminated `{{` is pushed through verbatim, not eaten.
        assert_eq!(
            render_description("broken {{oops", &HashMap::new()),
            "broken {{oops"
        );
    }

    #[test]
    fn ticket_render_stage_description_fills_own_fields() {
        let config = KanbanConfig::parse(SHIPPED_YAML).unwrap();
        let fm = Frontmatter::parse(
            "---\nkanban_stage: blocked\nkanban_blocked_reason: needs_human\n---\nbody\n",
        );
        let ticket = KanbanTicket::from_frontmatter("kanban/foo", &fm).unwrap();
        let rendered = ticket.render_stage_description(&config).unwrap();
        assert!(rendered.contains("needs_human"), "{rendered:?}");
    }

    #[test]
    fn render_stage_description_substitutes_priority() {
        let config = KanbanConfig::parse(
            "swimlanes:\n  - id: inbox\n    name: Inbox\n    description: \"priority {{priority}}\"\ntransitions: []\n",
        )
        .unwrap();
        let fm = Frontmatter::parse("---\nkanban_stage: inbox\nkanban_priority: high\n---\n");
        let ticket = KanbanTicket::from_frontmatter("kanban/foo", &fm).unwrap();
        assert_eq!(
            ticket.render_stage_description(&config).unwrap(),
            "priority high"
        );
    }

    const FULL: &str = "---\n\
kanban_stage: doing\n\
kanban_title: Fix login bug\n\
kanban_repo: rust_note\n\
kanban_blocked_reason: needs_access\n\
kanban_urgent: \"true\"\n\
kanban_priority: high\n\
kanban_trigger_on_quota: \"false\"\n\
kanban_last_actor: ai\n\
kanban_updated_at: 2026-12-05T10:00:00Z\n\
kanban_stage_history: \"inbox@human@2026-12-01T09:00:00Z, planning@ai@2026-12-02T09:00:00Z\"\n\
---\n\
# Fix login bug\n\nSome notes.\n";

    fn parse(content: &str) -> Option<KanbanTicket> {
        let fm = Frontmatter::parse(content);
        KanbanTicket::from_frontmatter("kanban/fix-login-bug", &fm)
    }

    #[test]
    fn full_frontmatter_parses_every_field() {
        let ticket = parse(FULL).expect("full frontmatter is a valid ticket");
        assert_eq!(ticket.id, "kanban/fix-login-bug");
        assert_eq!(ticket.stage, "doing");
        assert_eq!(ticket.title.as_deref(), Some("Fix login bug"));
        assert_eq!(ticket.repo.as_deref(), Some("rust_note"));
        assert_eq!(ticket.blocked_reason.as_deref(), Some("needs_access"));
        assert!(ticket.urgent);
        assert_eq!(ticket.priority, Priority::High);
        assert!(!ticket.trigger_on_quota);
        assert_eq!(ticket.last_actor.as_deref(), Some("ai"));
        assert!(ticket.updated_at.is_some());
        assert_eq!(ticket.stage_history.len(), 2);
        assert_eq!(ticket.stage_history[0].0, "inbox");
        assert_eq!(ticket.stage_history[0].1, "human");
        assert_eq!(ticket.stage_history[1].0, "planning");
        assert_eq!(ticket.stage_history[1].1, "ai");
    }

    #[test]
    fn missing_kanban_stage_is_none() {
        assert!(parse("---\nkanban_title: Orphan\n---\nbody\n").is_none());
        assert!(parse("# Just a note\nno frontmatter at all\n").is_none());
    }

    #[test]
    fn blank_kanban_stage_is_none() {
        assert!(parse("---\nkanban_stage: \"   \"\n---\n").is_none());
    }

    #[test]
    fn minimal_ticket_fills_defaults() {
        let ticket = parse("---\nkanban_stage: inbox\n---\n").expect("minimal is valid");
        assert_eq!(ticket.stage, "inbox");
        assert!(ticket.title.is_none());
        assert!(ticket.repo.is_none());
        assert!(ticket.blocked_reason.is_none());
        assert!(!ticket.urgent);
        assert_eq!(ticket.priority, Priority::Medium);
        assert!(!ticket.trigger_on_quota);
        assert!(ticket.last_actor.is_none());
        assert!(ticket.updated_at.is_none());
        assert!(ticket.stage_history.is_empty());
    }

    #[test]
    fn bad_rfc3339_timestamp_degrades_to_none() {
        let ticket = parse("---\nkanban_stage: inbox\nkanban_updated_at: not-a-date\n---\n")
            .expect("ticket still valid even with a bad timestamp");
        assert!(ticket.updated_at.is_none());
    }

    #[test]
    fn stage_history_drops_malformed_entries_but_keeps_good_ones() {
        let ticket = parse(
            "---\nkanban_stage: inbox\nkanban_stage_history: \"inbox@human@2026-12-01T09:00:00Z, broken@nodate, @human@2026-12-02T09:00:00Z, noactor@2026-12-02T09:00:00Z, doing@ai@2026-12-03T09:00:00Z\"\n---\n",
        )
        .expect("valid");
        let stages: Vec<&str> = ticket
            .stage_history
            .iter()
            .map(|(s, _, _)| s.as_str())
            .collect();
        assert_eq!(stages, vec!["inbox", "doing"]);
    }

    #[test]
    fn stage_history_empty_or_missing_is_empty_vec() {
        let missing = parse("---\nkanban_stage: inbox\n---\n").expect("valid");
        assert!(missing.stage_history.is_empty());
        let empty =
            parse("---\nkanban_stage: inbox\nkanban_stage_history: \"\"\n---\n").expect("valid");
        assert!(empty.stage_history.is_empty());
    }

    #[test]
    fn urgent_and_trigger_on_quota_parse_case_insensitively_and_default_false() {
        let t = parse("---\nkanban_stage: inbox\nkanban_urgent: TRUE\n---\n").unwrap();
        assert!(t.urgent);
        let t = parse("---\nkanban_stage: inbox\nkanban_urgent: nonsense\n---\n").unwrap();
        assert!(!t.urgent);
        let t = parse("---\nkanban_stage: inbox\n---\n").unwrap();
        assert!(!t.urgent);
        assert!(!t.trigger_on_quota);
    }

    #[test]
    fn priority_parses_case_insensitively_and_defaults_medium() {
        let t = parse("---\nkanban_stage: inbox\nkanban_priority: LOW\n---\n").unwrap();
        assert_eq!(t.priority, Priority::Low);
        let t = parse("---\nkanban_stage: inbox\nkanban_priority: \" High \"\n---\n").unwrap();
        assert_eq!(t.priority, Priority::High);
        let t = parse("---\nkanban_stage: inbox\nkanban_priority: nonsense\n---\n").unwrap();
        assert_eq!(t.priority, Priority::Medium);
        let t = parse("---\nkanban_stage: inbox\n---\n").unwrap();
        assert_eq!(t.priority, Priority::Medium);
    }

    #[test]
    fn serializes_stage_and_timestamps() {
        let ticket = parse(FULL).unwrap();
        let json = serde_json::to_value(&ticket).unwrap();
        assert_eq!(json["stage"], "doing");
        assert_eq!(json["priority"], "high");
        assert_eq!(json["updated_at"], "2026-12-05T10:00:00Z");
        let minimal = parse("---\nkanban_stage: inbox\n---\n").unwrap();
        let json = serde_json::to_value(&minimal).unwrap();
        assert!(json["updated_at"].is_null());
    }
}
