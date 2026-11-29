//! Every context request leaves one outcome row, including the ones that do
//! not inject, with the two kinds of omission counted apart.

mod support;

use application::claims::{Claims, NewClaim};
use application::context_settings::{ContextMode, ContextSettings};
use application::decisions::Decisions;
use application::injection::{ContextInjection, InjectionRequest, InjectionStore};
use application::projects::canonicalize_location;
use domain::claims::ClaimKind;
use rusqlite::Connection;

/// Points `project` at a real temporary directory so it can be resolved.
fn register_directory(test: &support::TestStore, project: &str) -> String {
    let directory = test.root.join(format!("workspace-{project}"));
    std::fs::create_dir_all(&directory).expect("workspace");
    let location = canonicalize_location(&directory.to_string_lossy()).expect("canonical");
    Connection::open(test.root.join("app.db"))
        .expect("raw")
        .execute(
            "UPDATE projects SET location = ?1 WHERE id = ?2",
            [&location, project],
        )
        .expect("relocate project");
    directory.to_string_lossy().into_owned()
}

fn request(path: &str, session: &str, prompt: &str) -> InjectionRequest {
    InjectionRequest {
        canonical_path: path.to_string(),
        session_id: session.to_string(),
        prompt: prompt.to_string(),
        ..InjectionRequest::default()
    }
}

fn set_mode(test: &support::TestStore, project: &str, mode: ContextMode, budget: Option<usize>) {
    ContextSettings::new(test.store.clone())
        .set(project, mode, budget)
        .expect("set mode");
}

fn seed(test: &support::TestStore, project: &str) {
    support::decision(
        &test.store,
        project,
        "cache",
        "Como fazer cache da API?",
        "Cache em memória",
    );
    Claims::new(test.store.clone())
        .create(NewClaim {
            source_version: None,
            qualifiers: vec![application::qualifiers::KnowledgeQualifier {
                kind: application::qualifiers::QualifierKind::Scope,
                text: application::context::GLOBAL_SCOPE.into(),
                artifact_id: None,
            }],
            project_id: project.to_string(),
            kind: ClaimKind::Convention,
            statement: "Mensagens de erro em português".to_string(),
            valid_from: Some("2020-01-01".to_string()),
            valid_until: None,
            source_decision_id: None,
        })
        .expect("claim");
}

#[derive(Debug)]
struct Row {
    outcome: String,
    project_id: Option<String>,
    considered: i64,
    omitted_budget: i64,
    omitted_delivered: i64,
    tokens: i64,
    ms: i64,
}

fn rows(test: &support::TestStore) -> Vec<Row> {
    let connection = Connection::open(test.root.join("app.db")).expect("raw");
    let mut statement = connection
        .prepare(
            "SELECT outcome, project_id, considered, omitted_budget, \
             omitted_delivered, tokens, ms FROM context_requests ORDER BY id",
        )
        .expect("prepare");
    statement
        .query_map([], |row| {
            Ok(Row {
                outcome: row.get(0)?,
                project_id: row.get(1)?,
                considered: row.get(2)?,
                omitted_budget: row.get(3)?,
                omitted_delivered: row.get(4)?,
                tokens: row.get(5)?,
                ms: row.get(6)?,
            })
        })
        .expect("query")
        .collect::<Result<Vec<_>, _>>()
        .expect("rows")
}

#[test]
fn an_injected_request_is_recorded() {
    let test = support::open("requests-injected", &["p1"]);
    let path = register_directory(&test, "p1");
    seed(&test, "p1");
    set_mode(&test, "p1", ContextMode::Inject, None);

    ContextInjection::new(test.store.clone())
        .prepare(request(&path, "s1", "cache da API"))
        .expect("prepare");

    let rows = rows(&test);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome, "injected");
    assert_eq!(rows[0].project_id.as_deref(), Some("p1"));
    assert!(rows[0].considered >= 2, "row: {:?}", rows[0]);
    assert!(rows[0].tokens > 0, "row: {:?}", rows[0]);
    assert!(rows[0].ms >= 0);
}

#[test]
fn all_delivered_is_recorded_with_the_delivered_omission() {
    let test = support::open("requests-all-delivered", &["p1"]);
    let path = register_directory(&test, "p1");
    seed(&test, "p1");
    set_mode(&test, "p1", ContextMode::Inject, None);
    let injection = ContextInjection::new(test.store.clone());
    assert!(injection
        .prepare(request(&path, "s1", "cache da API"))
        .expect("first")
        .block
        .is_some());
    assert!(injection
        .prepare(request(&path, "s1", "cache da API"))
        .expect("second")
        .block
        .is_none());

    let rows = rows(&test);
    let second = &rows[1];
    assert_eq!(second.outcome, "all_delivered");
    assert!(second.omitted_delivered >= 1, "row: {second:?}");
    assert_eq!(second.omitted_budget, 0, "row: {second:?}");
}

#[test]
fn no_match_is_recorded() {
    let test = support::open("requests-no-match", &["p1"]);
    let path = register_directory(&test, "p1");
    set_mode(&test, "p1", ContextMode::Inject, None);

    let outcome = ContextInjection::new(test.store.clone())
        .prepare(request(&path, "s1", "xyzzy plugh"))
        .expect("prepare");
    assert!(outcome.block.is_none());

    let rows = rows(&test);
    assert_eq!(rows[0].outcome, "no_match");
    assert_eq!(rows[0].considered, 0);
}

#[test]
fn disabled_and_unregistered_are_recorded() {
    let test = support::open("requests-off", &["p1"]);
    let path = register_directory(&test, "p1");
    set_mode(&test, "p1", ContextMode::Off, None);
    let injection = ContextInjection::new(test.store.clone());
    injection
        .prepare(request(&path, "s1", "cache da API"))
        .expect("disabled");

    let outside = test.root.join("outside");
    std::fs::create_dir_all(&outside).expect("outside");
    injection
        .prepare(request(&outside.to_string_lossy(), "s1", "cache da API"))
        .expect("unregistered");

    let rows = rows(&test);
    assert_eq!(rows[0].outcome, "disabled");
    assert_eq!(rows[0].project_id.as_deref(), Some("p1"));
    assert_eq!(rows[1].outcome, "unregistered");
    assert_eq!(rows[1].project_id, None);
}

#[test]
fn budget_and_delivered_omissions_are_counted_apart() {
    let test = support::open("requests-omitted", &["p1"]);
    let path = register_directory(&test, "p1");
    seed(&test, "p1");
    set_mode(&test, "p1", ContextMode::Inject, None);
    let injection = ContextInjection::new(test.store.clone());
    assert!(injection
        .prepare(request(&path, "s1", "cache da API"))
        .expect("first")
        .block
        .is_some());

    let decision = Decisions::new(test.store.clone())
        .list(&Default::default())
        .expect("list")
        .decisions[0]
        .decision_id
        .clone();
    Decisions::new(test.store.clone())
        .revise(&decision, support::rationale("Novo motivo."))
        .expect("revise");
    set_mode(&test, "p1", ContextMode::Inject, Some(50));
    assert!(injection
        .prepare(request(&path, "s1", "cache da API"))
        .expect("budgeted")
        .block
        .is_none());

    let last = rows(&test).pop().expect("row");
    assert!(
        last.omitted_delivered >= 1,
        "the claim was delivered: {last:?}"
    );
    assert!(
        last.omitted_budget >= 1,
        "the revised decision did not fit: {last:?}"
    );
}

#[test]
fn request_rows_older_than_ninety_days_are_pruned() {
    let test = support::open("requests-prune", &["p1"]);
    let connection = Connection::open(test.root.join("app.db")).expect("raw");
    connection
        .execute(
            "INSERT INTO context_requests \
             (created_at, project_id, outcome, considered, omitted_budget, \
              omitted_delivered, tokens, ms) \
             VALUES ('2020-01-01T00:00:00Z', NULL, 'injected', 1, 0, 0, 1, 1)",
            [],
        )
        .expect("old row");
    connection
        .execute(
            "INSERT INTO context_requests \
             (created_at, project_id, outcome, considered, omitted_budget, \
              omitted_delivered, tokens, ms) \
             VALUES (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), NULL, 'injected', 1, 0, 0, 1, 1)",
            [],
        )
        .expect("recent row");

    let pruned = test
        .store
        .prune_context_requests(90)
        .expect("prune context requests");
    assert_eq!(pruned, 1);
    let remaining: i64 = connection
        .query_row("SELECT COUNT(*) FROM context_requests", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(remaining, 1);
}
