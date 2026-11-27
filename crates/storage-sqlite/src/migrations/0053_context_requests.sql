-- One row per POST /v1/context request, including the ones that do not inject.
-- The outcome says why: injected, no_match, all_delivered, disabled or
-- unregistered. omitted_budget counts items left out by the token budget;
-- omitted_delivered counts items skipped because the session already received
-- them. Never stores prompt text, a file path or a session id.
CREATE TABLE context_requests (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    created_at TEXT NOT NULL,
    project_id TEXT,
    outcome TEXT NOT NULL,
    considered INTEGER NOT NULL,
    omitted_budget INTEGER NOT NULL,
    omitted_delivered INTEGER NOT NULL,
    tokens INTEGER NOT NULL,
    ms INTEGER NOT NULL
);

CREATE INDEX idx_context_requests_created_at ON context_requests(created_at);
