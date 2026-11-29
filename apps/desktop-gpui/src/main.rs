//! xemnas desktop shell.
//!
//! Composition root: opens the SQLite store, recovers interrupted jobs, starts
//! the jobs worker and the loopback-only local API, and mounts the Projects use
//! case into the shell. Opening the database is the only place the desktop app
//! names a storage type; the UI layer never sees SQL nor HTTP. A startup failure
//! paints the documented error state instead of panicking (MVP-SPEC §14).
#![warn(missing_docs)]

use gpui::prelude::*;
use gpui::{
    point, px, size, App, Bounds, KeyBinding, TitlebarOptions, WindowBackgroundAppearance,
    WindowBounds, WindowOptions,
};
use gpui_platform::application;
use storage_sqlite::{SqliteStore, StorageError};

use std::sync::Arc;
use xemnas_desktop::app::{
    ActivitySource, AdjustItem, CaptureStatus, ConfirmItem, FocusSearch, GoContext, GoDecisions,
    GoMap, GoOverview, GoReview, NextItem, OpenProof, PaletteClose, PaletteDown, PaletteRun,
    PaletteUp, PickerClose, PickerDown, PickerRun, PickerUp, PrevItem, RejectItem, ReviewAccepted,
    ReviewClose, ReviewEffect, ReviewNextSource, ReviewPrevSource, ReviewToday, SaveEditor, Shell,
    SnoozeItem, TabNext, TabPrev, ToggleFocusMode, TogglePalette, ToggleProjectPicker, ToggleQueue,
};
use xemnas_desktop::screens::settings::SettingsServices;
use xemnas_desktop::startup_error::StartupError;
use xemnas_desktop::ui::search_field::{
    Backspace, Clear, Copy, Cut, Delete, End, Home, Left, Paste, Right, SelectAll, SelectLeft,
    SelectRight,
};

mod demo;

// Windows resources (icon ID 1 + version info) compiled once by
// tools/brand-icon.ps1 and handed straight to the linker: no build script runs,
// which this machine's Application Control policy would block on every rebuild.
// Cargo runs rustc from the workspace root, so the path is relative to it.
#[cfg(all(target_os = "windows", target_env = "msvc"))]
#[link(
    name = "apps/desktop-gpui/assets/brand/xemnas.res",
    kind = "static",
    modifiers = "+verbatim,-bundle"
)]
extern "C" {}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.iter().any(|argument| argument == "--version") {
        println!("xemnas {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if let Some(index) = arguments
        .iter()
        .position(|argument| argument == "--register-project")
    {
        std::process::exit(register_project(
            arguments.get(index + 1).map(String::as_str),
        ));
    }
    if let Some(index) = arguments
        .iter()
        .position(|argument| argument == "--autostart")
    {
        std::process::exit(autostart(arguments.get(index + 1).map(String::as_str)));
    }
    // Resident core without a window (ADR-0019): the API, the jobs workers and
    // the reconciler keep running; the shell opens when it is asked to.
    let background = arguments.iter().any(|argument| argument == "--background");
    if let Err(error) = telemetry::init() {
        eprintln!("telemetry init failed: {error}");
    }
    // Suppress job-handler panic payloads (PRIV-001) without changing any other
    // panic behavior.
    application::jobs::install_panic_sanitizer();

    if std::env::args().any(|argument| argument == "--demo") {
        let store = match demo_startup_error() {
            Some(error) => Err(error),
            None => demo::store().map_err(|error| StartupError::CannotOpen {
                detail: error.to_string(),
            }),
        };
        let ai = demo::ai_settings();
        // Sample paths and a fictitious port: the demo starts no API, and the
        // OpenCode section reports on these as on any other environment.
        let data_dir = std::env::temp_dir().join("xemnas-demo");
        let environment = application::integration::IntegrationEnvironment {
            outbox_dir: data_dir.join("outbox"),
            runtime_dir: data_dir.join("runtime"),
            data_dir,
            api: Some(application::integration::LocalApiEndpoint {
                port: 51234,
                protocol_version: local_api::PROTOCOL_VERSION,
            }),
        };
        // The demo lists sample models, offers no ChatGPT sign-in and reports
        // a sample Claude Code: it never touches the network, the OS key vault
        // or a local CLI.
        let providers = ProviderPorts {
            catalog: Some(std::sync::Arc::new(demo::SampleCatalog)),
            account: None,
            claude_code: Some(std::sync::Arc::new(demo::SampleClaudeCode)),
        };
        let overview = overview_api(ai.clone(), Arc::new(ai_provider::ChatGptSession::default()));
        let services = settings_services(
            Box::new(ai.clone()),
            providers,
            store.as_ref().ok(),
            environment,
            ai,
        );
        run_shell_mode(
            store,
            services,
            overview,
            Box::new(|_| Arc::new(demo::SampleKnowledgeReview)),
            approvals_api(
                demo::ai_settings(),
                Arc::new(ai_provider::ChatGptSession::default()),
            ),
            true,
            demo_capture_status(),
            None,
        );
        return;
    }

    let paths = application::AppPaths::from_env();
    // One owner per database (ADR-0019): the second launch asks the resident
    // process to show the window and leaves, never opening a second store.
    let _instance_lock = match acquire_instance_lock(&paths.runtime_dir) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            if show_running_instance(&paths.runtime_dir) {
                println!("xemnas is already running; asked it to show the window");
                return;
            }
            eprintln!(
                "xemnas is already running, but its API did not answer; not opening a second copy"
            );
            std::process::exit(1);
        }
        Err(error) => {
            eprintln!("could not lock the instance file: {error}");
            std::process::exit(1);
        }
    };
    let store = match SqliteStore::open(&paths.database) {
        Ok(store) => store,
        Err(error) => {
            // The shell logs the technical detail through `tracing` and paints a
            // screen for the cause; the raw error only feeds "Copy details".
            let providers =
                provider_ports(&std::sync::Arc::new(ai_provider::ChatGptSession::default()));
            let services = SettingsServices {
                ai: Box::new(ai_settings(&paths.ai_profile)),
                catalog: providers.catalog,
                account: providers.account,
                claude_code: providers.claude_code,
                integration: None,
                diagnostics: None,
            };
            run_shell_mode(
                Err(startup_error(error)),
                services,
                overview_api(ai_settings(&paths.ai_profile), Arc::default()),
                review_api(ai_settings(&paths.ai_profile), Arc::default()),
                approvals_api(ai_settings(&paths.ai_profile), Arc::default()),
                false,
                CaptureStatus::Unavailable,
                None,
            );
            return;
        }
    };

    // Context request rows live for 90 days: enough for a long dogfood window,
    // short enough that the audit cannot pile up forever.
    if let Err(error) = application::injection::InjectionStore::prune_context_requests(&store, 90) {
        tracing::warn!(
            error = %error,
            operation = "context_requests_prune",
            "could not prune context requests"
        );
    }

    let mut jobs = application::jobs::Jobs::new(store.clone());
    // Every job lane shares one cap on concurrent provider calls.
    // "Análises em paralelo" is read once here; a change applies on restart.
    let parallel = jobs
        .parallel_analyses()
        .unwrap_or(application::limiter::DEFAULT_PARALLEL);
    let limiter = application::limiter::ProviderLimiter::new(usize::from(parallel));

    // AI settings: the profile file is seeded with the offline default so the
    // inbox keeps working without any provider (MVP-SPEC §7 line 404).
    let ai_profile_path = paths.ai_profile.clone();
    let settings = ai_settings(&ai_profile_path);
    // One ChatGPT session per process: Settings (sign-in, models) and the
    // jobs worker (extraction) share it so token refreshes never race.
    let chatgpt = std::sync::Arc::new(ai_provider::ChatGptSession::default());
    let routing = Arc::new(application::context_routing::RoutingLookup::new(
        Arc::new(store.clone()),
        Arc::new(settings.clone()),
    ));
    jobs.register(
        application::context_routing::CONTEXT_ROUTING_KIND,
        Arc::new({
            let judge = application::context_routing::JudgeContextAmbiguity::new(
                store.clone(),
                settings.clone(),
                ai_provider::ProviderFactory::new(chatgpt.clone()),
            );
            move |record: &application::jobs::JobRecord| {
                judge
                    .run(&record.id)
                    .map_err(|_| application::jobs::JobFailure::Failed)
            }
        }),
    );
    match settings.load_or_seed() {
        Ok(_) => tracing::info!(
            path = %ai_profile_path.display(),
            operation = "ai_profile",
            "AI profile ready"
        ),
        Err(error) => tracing::error!(
            error = %error,
            operation = "ai_profile",
            "could not load the AI profile"
        ),
    }

    // Capture analysis reloads the profile on every run, so a Settings change
    // takes effect without a restart. The offline fake stays the default; the
    // external provider is only reachable with consent and a stored key.
    let analyze = std::sync::Arc::new({
        let analysis = application::analysis::AnalyzeCapture::new(
            store.clone(),
            settings.clone(),
            ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
        );
        move |record: &application::jobs::JobRecord| analyze_capture(&analysis, record)
    });
    // Sessions and documentation share the handler but not the lane.
    jobs.register(application::jobs::ANALYZE_CAPTURE_KIND, analyze.clone());
    jobs.register(application::jobs::ANALYZE_DOCUMENT_KIND, analyze);
    // The four suggestion kinds batch: when a job runs, the oldest queued
    // jobs of its kind join it and one provider call answers up to
    // `BATCH_SIZE` subjects (docs/arquitetura/desempenho-e-escala.md).
    // After an adoption, earlier decisions related to the new one are judged
    // by the configured provider and stored as suggestions.
    jobs.register_batch(
        application::relation_suggestions::RELATION_JOB_KIND,
        application::batching::BATCH_SIZE,
        std::sync::Arc::new({
            let finder = application::relation_suggestions::RelationFinder::new(
                store.clone(),
                settings.clone(),
                ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
            )
            .with_language(interface_language());
            move |records: &[application::jobs::JobRecord]| {
                let ids: Vec<&str> = records.iter().map(|job| job.payload.as_str()).collect();
                finder
                    .run_many(&ids)
                    .into_iter()
                    .map(|result| match result {
                        Ok(stored) => {
                            tracing::info!(
                                stored,
                                operation = "suggest_relations",
                                "relations judged"
                            );
                            Ok(())
                        }
                        Err(application::relation_suggestions::RelationFindError::Deferred(
                            retry_after,
                        )) => Err(application::jobs::JobFailure::Deferred { retry_after }),
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                operation = "suggest_relations",
                                "failed"
                            );
                            Ok(())
                        }
                    })
                    .collect()
            }
        }),
    );
    // The context an adopted decision states becomes suggested rules.
    jobs.register_batch(
        application::claim_suggestions::CLAIM_JOB_KIND,
        application::batching::BATCH_SIZE,
        std::sync::Arc::new({
            let finder = application::claim_suggestions::ClaimFinder::new(
                store.clone(),
                settings.clone(),
                ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
            );
            move |records: &[application::jobs::JobRecord]| {
                let ids: Vec<&str> = records.iter().map(|job| job.payload.as_str()).collect();
                finder
                    .run_many(&ids)
                    .into_iter()
                    .map(|result| match result {
                        Ok(stored) => {
                            tracing::info!(stored, operation = "derive_claims", "context derived");
                            Ok(())
                        }
                        Err(application::claim_suggestions::ClaimSuggestionError::Deferred(
                            retry_after,
                        )) => Err(application::jobs::JobFailure::Deferred { retry_after }),
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                operation = "derive_claims",
                                "failed"
                            );
                            Ok(())
                        }
                    })
                    .collect()
            }
        }),
    );
    // Adopted decisions get the search terms their own text lacks. The job is
    // per project: the queued ones of a project run as one.
    jobs.register_batch(
        application::search_terms::SEARCH_TERMS_JOB_KIND,
        application::search_terms::MAX_COALESCED_JOBS,
        std::sync::Arc::new({
            let finder = application::search_terms::SearchTermFinder::new(
                store.clone(),
                settings.clone(),
                ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
            );
            move |records: &[application::jobs::JobRecord]| {
                let projects: Vec<&str> = records.iter().map(|job| job.payload.as_str()).collect();
                finder
                    .run_projects(&projects)
                    .into_iter()
                    .map(|result| match result {
                        Ok(written) => {
                            tracing::info!(
                                written,
                                operation = "derive_search_terms",
                                "terms written"
                            );
                            Ok(())
                        }
                        Err(application::search_terms::SearchTermError::Deferred(retry_after)) => {
                            Err(application::jobs::JobFailure::Deferred { retry_after })
                        }
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                operation = "derive_search_terms",
                                "failed"
                            );
                            Ok(())
                        }
                    })
                    .collect()
            }
        }),
    );
    // A decision no file tied to the map asks which components it governs.
    jobs.register_batch(
        application::link_suggestions::LINK_JOB_KIND,
        application::batching::BATCH_SIZE,
        std::sync::Arc::new({
            let finder = application::link_suggestions::LinkFinder::new(
                store.clone(),
                settings.clone(),
                ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
            )
            .with_language(interface_language());
            move |records: &[application::jobs::JobRecord]| {
                let ids: Vec<&str> = records.iter().map(|job| job.payload.as_str()).collect();
                finder
                    .run_many(&ids)
                    .into_iter()
                    .map(|result| match result {
                        Ok(stored) => {
                            tracing::info!(stored, operation = "suggest_links", "links proposed");
                            Ok(())
                        }
                        Err(application::link_suggestions::LinkFindError::Deferred(
                            retry_after,
                        )) => Err(application::jobs::JobFailure::Deferred { retry_after }),
                        Err(error) => {
                            tracing::warn!(
                                error = %error,
                                operation = "suggest_links",
                                "failed"
                            );
                            Ok(())
                        }
                    })
                    .collect()
            }
        }),
    );
    // The automatic judge runs here, not on a screen: it is queued when a job
    // that may create items completes (nothing in manual mode) and covers all
    // projects in one pass. The Revisão screen shares this instance, so the
    // two never judge together and ask the provider through the same limiter.
    let judge: Arc<dyn application::auto_approval::ApprovalsApi> = Arc::new(
        application::auto_approval::Approvals::new(
            store.clone(),
            Arc::new(application::adoption::Adoption::new(store.clone())),
            settings.clone(),
            ai_provider::ProviderFactory::new(chatgpt.clone()).with_limiter(limiter.clone()),
        )
        .with_language(interface_language()),
    );
    jobs.register(
        application::auto_approval::REVIEW_JOB_KIND,
        application::auto_approval::review_job(judge.clone()),
    );
    let observed = store.clone();
    jobs.observe_with(move |event| match event {
        application::jobs::JobEvent::Finished(outcome) => {
            tracing::info!(
                job_id = %outcome.job_id,
                kind = %outcome.kind,
                state = outcome.state.as_str(),
                attempts = outcome.attempts,
                "job finished"
            );
            if let Err(error) = application::auto_approval::queue_review_after(
                &observed,
                &outcome.kind,
                outcome.state,
            ) {
                tracing::warn!(error = %error, operation = "queue_review", "could not queue");
            }
        }
        application::jobs::JobEvent::StorageError(detail) => {
            tracing::error!(
                error = %detail,
                operation = "jobs_worker",
                "jobs worker stopped on a storage failure"
            );
        }
    });

    // Recovery must finish before the worker starts: a failed recovery means the
    // queue is unreconciled, so the worker stays down and the window still opens.
    let local_jobs = observation_jobs(store.clone());
    let (worker, local_worker, reconciler) = match jobs.recover() {
        Ok(report) => {
            tracing::info!(
                requeued = report.requeued,
                failed = report.failed,
                operation = "recover_jobs",
                "recovered interrupted jobs"
            );
            (
                Some(jobs.spawn_workers(usize::from(parallel))),
                Some(local_jobs.spawn_workers(1)),
                Some(ObservationReconciler::spawn(
                    store.clone(),
                    settings.clone(),
                )),
            )
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                operation = "recover_jobs",
                "could not recover interrupted jobs; the jobs worker will not start"
            );
            (None, None, None)
        }
    };

    // Import whatever the adapter parked in the outbox while the desktop was
    // closed (MVP-SPEC §7.2). It runs after the jobs recovery and before the
    // local API starts, so the queue is reconciled first and the adapter only
    // discovers an app whose pending captures are already being imported.
    // Transient items stay in `pending` for the next start; a drain failure
    // only logs (MVP-SPEC §14 - an integration problem never blocks the app).
    drain_outbox(&store, &paths.outbox_dir);

    // The resident process answers `/v1/app/show` through this channel: the
    // main thread owns the window, the API thread only asks.
    let (show_tx, show_rx) = std::sync::mpsc::channel::<()>();
    let show_window: local_api::ShowWindow = std::sync::Arc::new(move || {
        let _ = show_tx.send(());
    });
    // A second launch with `--register-project` delegates here, so only the
    // resident process ever writes the database.
    let register_service: local_api::RegisterProject = {
        let store = store.clone();
        let outbox = paths.outbox_dir.clone();
        std::sync::Arc::new(move |directory: &str| {
            match register_with_injection(&store, directory) {
                Ok(message) => {
                    drain_outbox(&store, &outbox);
                    Ok(message)
                }
                Err(message) => Err(message),
            }
        })
    };

    // The local API shares the process lifetime: it runs on its own Tokio
    // runtime thread beside the jobs worker, and a startup failure is logged
    // while the window still opens (MVP-SPEC §14 - a broken integration must
    // never block the rest of the app).
    let api = match start_local_api(
        store.clone(),
        &paths.runtime_dir,
        routing.clone(),
        Some(show_window),
        Some(register_service),
    ) {
        Ok(api) => Some(api),
        Err(error) => {
            tracing::error!(
                error = %error,
                operation = "local_api_start",
                "could not start the local API; the window still opens"
            );
            None
        }
    };

    let capture = if api.is_some() {
        CaptureStatus::Listening
    } else {
        CaptureStatus::Unavailable
    };
    let environment = application::integration::IntegrationEnvironment {
        data_dir: paths.data_dir.clone(),
        outbox_dir: paths.outbox_dir.clone(),
        runtime_dir: paths.runtime_dir.clone(),
        api: api
            .as_ref()
            .map(|api| application::integration::LocalApiEndpoint {
                port: api.address().port(),
                protocol_version: local_api::PROTOCOL_VERSION,
            }),
    };
    let judge = judge.clone();
    let open_shell = |store: &SqliteStore| {
        let settings = ai_settings(&paths.ai_profile);
        let services = settings_services(
            Box::new(settings.clone()),
            provider_ports(&chatgpt),
            Some(store),
            environment.clone(),
            settings.clone(),
        );
        let overview = overview_api(settings.clone(), chatgpt.clone());
        let reviewer = review_api(settings, chatgpt.clone());
        let judge = judge.clone();
        let approvals: ApprovalsFactory = Box::new(move |_| judge.clone());
        run_shell_mode(
            Ok(store.clone()),
            services,
            overview,
            reviewer,
            approvals,
            false,
            capture,
            Some(routing.clone()),
        );
    };

    // A resident process drains on its own, even with the window closed.
    let _drain = spawn_periodic_drain(store.clone(), paths.outbox_dir.clone());

    if background {
        tracing::info!(operation = "background", "core running without a window");
        while show_rx.recv().is_ok() {
            open_shell(&store);
            // Requests that arrived while the window was open must not reopen
            // it one by one after it closes.
            while show_rx.try_iter().next().is_some() {}
        }
    } else {
        open_shell(&store);
    }

    // Graceful shutdown mirrors startup: stop the API first so the discovery
    // and per-session token files are removed, then stop the jobs worker.
    if let Some(api) = api {
        api.shutdown();
    }
    // Nobody waits on the provider limiter once the app is closing.
    limiter.close();
    if let Some(reconciler) = &reconciler {
        reconciler.stop();
    }
    for worker in [&worker, &local_worker].into_iter().flatten() {
        worker.stop();
    }
    if let Some(reconciler) = reconciler {
        if reconciler.thread.join().is_err() {
            tracing::error!(operation = "observation_reconciler", "reconciler panicked");
        }
    }
    for worker in [worker, local_worker].into_iter().flatten() {
        if let Err(error) = worker.join() {
            tracing::error!(
                error = %error,
                operation = "jobs_worker",
                "jobs worker stopped with an error"
            );
        }
    }
}

/// Independent local queue: remote provider handlers must never be registered here.
fn observation_jobs(store: SqliteStore) -> application::jobs::Jobs<SqliteStore> {
    let mut jobs = application::jobs::Jobs::new(store.clone());
    let refresh = application::observations::refresh::RefreshObservations::new(
        store,
        application::observations::reader::LocalObservationReader,
    );
    jobs.register(
        application::observations::refresh::REFRESH_OBSERVATIONS_KIND,
        Arc::new(move |record| refresh.run(record)),
    );
    jobs.observe_with(|event| {
        if let application::jobs::JobEvent::StorageError(detail) = event {
            tracing::error!(error = %detail, operation = "observation_worker", "worker stopped");
        }
    });
    jobs
}

/// Bounded scheduling over a fresh full project listing, not a bounded SQL read.
fn refresh_batch(mut ids: Vec<String>, cursor: &mut Option<String>) -> Vec<String> {
    ids.sort();
    ids.dedup();
    let start = cursor
        .as_ref()
        .map_or(0, |last| ids.partition_point(|id| id <= last));
    let batch: Vec<_> = ids[start..]
        .iter()
        .chain(ids[..start].iter())
        .take(64)
        .cloned()
        .collect();
    *cursor = batch.last().cloned();
    batch
}

/// Interruptible startup and periodic observation scheduling, independent of providers.
struct ObservationReconciler {
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: std::thread::JoinHandle<()>,
}

impl ObservationReconciler {
    fn spawn(store: SqliteStore, settings: AiSettings) -> Self {
        let stop = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let signal = stop.clone();
        let thread = std::thread::spawn(move || {
            let mut cursor = None;
            let mut gate = application::observations::reconcile::ReconcileGate::default();
            let documents = application::graph::prepared_documents(store.clone());
            let mut watch = application::documents::watch::DocumentWatch::default();
            loop {
                if *signal.0.lock().unwrap_or_else(|error| error.into_inner()) {
                    break;
                }
                match application::projects::ProjectRepository::list(&store) {
                    Ok(projects) => {
                        let ids = projects.into_iter().map(|project| project.id).collect();
                        // Edited documents reach Revisão only through the provider.
                        let documents_ready = settings.external_extraction_enabled();
                        for project_id in refresh_batch(ids, &mut cursor) {
                            if *signal.0.lock().unwrap_or_else(|error| error.into_inner()) {
                                break;
                            }
                            if let Err(error) = gate.reconcile(&store, &project_id) {
                                tracing::error!(error = %error, operation = "observation_refresh",
                                    "could not schedule refresh");
                            }
                            if !documents_ready {
                                continue;
                            }
                            match watch.tick(&documents, &project_id) {
                                Ok(application::documents::watch::WatchOutcome::Refreshed {
                                    queued,
                                }) if queued > 0 => tracing::info!(
                                    queued,
                                    operation = "document_watch",
                                    "queued edited documents"
                                ),
                                Ok(_) => {}
                                Err(error) => tracing::error!(error = %error,
                                    operation = "document_watch", "could not watch documents"),
                            }
                        }
                    }
                    Err(error) => tracing::error!(error = %error,
                        operation = "observation_reconciler", "could not list projects"),
                }
                let guard = signal.0.lock().unwrap_or_else(|error| error.into_inner());
                let (guard, _) = signal
                    .1
                    .wait_timeout_while(guard, std::time::Duration::from_secs(60), |stopped| {
                        !*stopped
                    })
                    .unwrap_or_else(|error| error.into_inner());
                if *guard {
                    break;
                }
            }
        });
        Self { stop, thread }
    }

    fn stop(&self) {
        *self
            .stop
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = true;
        self.stop.1.notify_all();
    }
}

/// The provider ports of the settings page (ADR-0004).
struct ProviderPorts {
    catalog: Option<std::sync::Arc<dyn application::providers::ModelCatalog>>,
    account: Option<std::sync::Arc<dyn application::providers::PlanAccount>>,
    claude_code: Option<std::sync::Arc<dyn application::providers::ClaudeCodeProbe>>,
}

/// Model catalog and ChatGPT sign-in over the process-wide ChatGPT session,
/// shared with the extraction jobs so token refreshes never race.
fn provider_ports(chatgpt: &std::sync::Arc<ai_provider::ChatGptSession>) -> ProviderPorts {
    ProviderPorts {
        catalog: Some(std::sync::Arc::new(ai_provider::HttpModelCatalog::new(
            chatgpt.clone(),
        ))),
        account: Some(chatgpt.clone()),
        claude_code: Some(std::sync::Arc::new(ai_provider::LocalClaudeCode)),
    }
}

/// The settings page's use cases. Integration and diagnostics read the
/// database, so they exist only when it opened.
fn settings_services<P, K>(
    ai: Box<dyn xemnas_desktop::screens::settings::AiBackend>,
    providers: ProviderPorts,
    store: Option<&SqliteStore>,
    environment: application::integration::IntegrationEnvironment,
    diagnostics_settings: application::profile::AiSettings<P, K>,
) -> SettingsServices
where
    P: application::profile::ProfileStore + Send + 'static,
    K: application::profile::SecretStore + Send + 'static,
{
    use xemnas_desktop::screens::settings::{DiagnosticsService, IntegrationService};
    let outbox_dir = environment.outbox_dir.clone();
    SettingsServices {
        ai,
        catalog: providers.catalog,
        account: providers.account,
        claude_code: providers.claude_code,
        integration: store.map(|store| {
            Box::new(IntegrationService::new(
                application::integration::Integration::new(store.clone(), environment),
                outbox_dir.clone(),
            )) as Box<dyn xemnas_desktop::screens::settings::IntegrationBackend>
        }),
        diagnostics: store.map(|store| {
            Box::new(DiagnosticsService::new(
                application::diagnostics::Diagnostics::new(
                    store.clone(),
                    diagnostics_settings,
                    outbox_dir,
                ),
                application::jobs::Jobs::new(store.clone()),
            )) as Box<dyn xemnas_desktop::screens::settings::DiagnosticsBackend>
        }),
    }
}

/// Concrete AI settings used by the composition root.
type AiSettings = application::profile::AiSettings<
    application::profile::FileProfileStore,
    ai_provider::KeyringSecretStore,
>;

/// AI settings over the profile file and the OS key vault. Settings do not
/// depend on the database, so the page still opens when it fails to load.
fn ai_settings(profile: &std::path::Path) -> AiSettings {
    application::profile::AiSettings::new(
        application::profile::FileProfileStore::new(profile),
        ai_provider::KeyringSecretStore::new(),
    )
}

/// The window material. Opaque by default: the system material showed a
/// strip of raw backdrop and a floating-card edge that read as a rendering
/// fault. `XEMNAS_BACKDROP=mica-alt|mica|acrylic` opts back into a material
/// for experiments; the glass frame only switches on in that case.
fn backdrop_from_env() -> WindowBackgroundAppearance {
    match std::env::var("XEMNAS_BACKDROP").as_deref() {
        Ok("acrylic") => WindowBackgroundAppearance::Blurred,
        Ok("mica") => WindowBackgroundAppearance::MicaBackdrop,
        Ok("mica-alt") => WindowBackgroundAppearance::MicaAltBackdrop,
        _ => WindowBackgroundAppearance::Opaque,
    }
}

/// Builds the project overview over the opened store.
type OverviewFactory = Box<dyn FnOnce(SqliteStore) -> Arc<dyn application::overview::OverviewApi>>;
type ReviewFactory =
    Box<dyn FnOnce(SqliteStore) -> Arc<dyn application::knowledge_review::KnowledgeReviewApi>>;
/// Builds the automatic review over the opened store.
type ApprovalsFactory =
    Box<dyn FnOnce(SqliteStore) -> Arc<dyn application::auto_approval::ApprovalsApi>>;

/// The automatic review accepts through the adoption path and asks the AI
/// profile's provider, loaded on every pass like the other jobs.
fn approvals_api<P, K>(
    settings: application::profile::AiSettings<P, K>,
    chatgpt: Arc<ai_provider::ChatGptSession>,
) -> ApprovalsFactory
where
    P: application::profile::ProfileStore + Send + Sync + 'static,
    K: application::profile::SecretStore + Send + Sync + 'static,
{
    Box::new(move |store| {
        let adoption: Arc<dyn application::adoption::AdoptionApi> =
            Arc::new(application::adoption::Adoption::new(store.clone()));
        Arc::new(
            application::auto_approval::Approvals::new(
                store,
                adoption,
                settings,
                ai_provider::ProviderFactory::new(chatgpt),
            )
            .with_language(interface_language()),
        )
    })
}

/// The language the interface shows now, read when a job asks the AI for
/// prose, so a change of language applies to the next request.
fn interface_language() -> application::output_language::LanguageSource {
    use application::output_language::OutputLanguage;
    Arc::new(|| OutputLanguage::from_tag(xemnas_desktop::i18n::current().id()))
}

fn review_api<P, K>(
    settings: application::profile::AiSettings<P, K>,
    chatgpt: Arc<ai_provider::ChatGptSession>,
) -> ReviewFactory
where
    P: application::profile::ProfileStore + Send + Sync + 'static,
    K: application::profile::SecretStore + Send + Sync + 'static,
{
    Box::new(move |store| {
        Arc::new(application::knowledge_review::KnowledgeReviewer::new(
            store,
            settings,
            ai_provider::ProviderFactory::new(chatgpt),
        ))
    })
}

/// The overview reloads the AI profile on every generation, like analysis.
fn overview_api<P, K>(
    settings: application::profile::AiSettings<P, K>,
    chatgpt: Arc<ai_provider::ChatGptSession>,
) -> OverviewFactory
where
    P: application::profile::ProfileStore + Send + Sync + 'static,
    K: application::profile::SecretStore + Send + Sync + 'static,
{
    Box::new(move |store| {
        let documents = application::graph::prepared_documents(store.clone());
        Arc::new(
            application::overview::ProjectOverviews::new(
                store,
                settings,
                ai_provider::ProviderFactory::new(chatgpt),
            )
            .with_documents(documents),
        )
    })
}

// The composition root receives every service the shell needs.
#[allow(clippy::too_many_arguments)]
fn run_shell_mode(
    store: Result<SqliteStore, StartupError>,
    settings: SettingsServices,
    overview: OverviewFactory,
    reviewer: ReviewFactory,
    approvals: ApprovalsFactory,
    demo: bool,
    capture: CaptureStatus,
    routing: Option<Arc<application::context_routing::RoutingLookup>>,
) {
    let backdrop = backdrop_from_env();
    // The status line reads the jobs table through the application port.
    let activity: Option<ActivitySource> = store.as_ref().ok().map(|store| {
        let store = store.clone();
        Arc::new(move || {
            application::jobs::JobRepository::list(&store)
                .ok()
                .map(|records| application::jobs::JobSummary::from_records(&records))
        }) as ActivitySource
    });
    application().run(move |cx: &mut App| {
        xemnas_desktop::fonts::register_embedded(cx);
        cx.bind_keys(key_bindings());

        let compact = demo && std::env::args().any(|argument| argument == "--compact");
        // Demo-only capture aids: a route to open, the second palette and a
        // window that opens without taking focus, so a screenshot needs no
        // input and never lands on whatever the user is doing.
        let argument_after = |flag: &str| {
            let arguments: Vec<String> = std::env::args().collect();
            arguments
                .iter()
                .position(|argument| argument == flag)
                .and_then(|index| arguments.get(index + 1).cloned())
        };
        let route = demo.then(|| argument_after("--open")).flatten();
        let background = demo && std::env::args().any(|argument| argument == "--background");
        // `--size WxH` sets the demo window for captures; `--compact` is
        // `--size 1180x760`. A size the app cannot show stops the demo.
        let requested = demo
            .then(|| argument_after("--size"))
            .flatten()
            .or_else(|| compact.then(|| COMPACT_SIZE.to_owned()));
        let (width, height) = match requested.as_deref().map(parse_window_size) {
            Some(Ok(dimensions)) => dimensions,
            Some(Err(error)) => {
                eprintln!("{error}");
                std::process::exit(2);
            }
            None => (1440.0, 1024.0),
        };
        let dimensions = size(px(width), px(height));
        // Off every monitor: the window renders for PrintWindow and never
        // covers anything on screen.
        let bounds = if background {
            Bounds::new(point(px(-12000.0), px(0.0)), dimensions)
        } else {
            Bounds::centered(None, dimensions, cx)
        };
        // The saved appearance applies before the first window, so the app
        // never flashes the default theme or language. The demo saves nothing
        // and takes `--theme <id>` and `--language <tag>` instead.
        let mut appearance = if demo {
            xemnas_desktop::ui::appearance::Appearance::default()
        } else {
            let file = application::AppPaths::from_env()
                .data_dir
                .join("settings")
                .join("appearance.json");
            let appearance = xemnas_desktop::ui::appearance::Appearance::load(&file);
            cx.set_global(xemnas_desktop::ui::appearance::AppearanceFile(file));
            appearance
        };
        if demo {
            if let Some(mode) = argument_after("--theme")
                .as_deref()
                .and_then(xemnas_desktop::ui::theme::ThemeMode::from_id)
            {
                appearance.theme = mode;
            }
            if let Some(id) = argument_after("--wallpaper") {
                appearance.wallpaper = xemnas_desktop::ui::appearance::Wallpaper::Builtin(id);
            }
            if let Some(language) = argument_after("--language")
                .as_deref()
                .and_then(xemnas_desktop::i18n::Language::from_id)
            {
                appearance.language = language;
            }
        }
        xemnas_desktop::ui::appearance::apply(cx, appearance);
        // When each project was last looked at (the Revisão's briefing); the
        // demo pretends the last look was before its sample data.
        if demo {
            cx.set_global(xemnas_desktop::ui::visits::DemoVisit(
                "2026-09-29T09:30:00Z".into(),
            ));
        } else {
            cx.set_global(xemnas_desktop::ui::visits::VisitsFile(
                application::AppPaths::from_env()
                    .data_dir
                    .join("settings")
                    .join("visits.json"),
            ));
        }
        let adoption: Option<Arc<dyn application::adoption::AdoptionApi>> = store
            .as_ref()
            .ok()
            .map(|store| -> Arc<dyn application::adoption::AdoptionApi> {
                Arc::new(application::adoption::Adoption::new(store.clone()))
            });
        let capture_progress = store.as_ref().ok().map(|store| {
            let reader = application::capture_progress::CaptureProgressReader(store.clone());
            let jobs = application::jobs::Jobs::new(store.clone());
            let read: xemnas_desktop::screens::inbox::ProgressRead =
                Arc::new(move |project| reader.recent(project, 8));
            let retry: xemnas_desktop::screens::inbox::ProgressRetry = Arc::new(move |job| {
                jobs.reprocess(job)
                    .map_err(|_| xemnas_desktop::i18n::app::reprocess_failed().into())
            });
            (read, retry)
        });
        let approvals: Option<Arc<dyn application::auto_approval::ApprovalsApi>> =
            store.as_ref().ok().map(|store| approvals(store.clone()));
        let (projects, inbox, decisions, context, map, overview) = match store {
            Ok(store) => (
                Ok(application::graph::prepared_projects(store.clone())),
                Some(application::inbox::Inbox::new(store.clone())),
                Some((
                    application::decisions::Decisions::new(store.clone()),
                    application::export::Export::new(store.clone()),
                    application::relations::DecisionRelations::new(store.clone()),
                    application::graph::KnowledgeGraph::new(store.clone()),
                )),
                Some(xemnas_desktop::screens::context::ContextServices {
                    reviewer: Some(reviewer(store.clone())),
                    decisions: application::decisions::Decisions::new(store.clone()),
                    claims: application::claims::Claims::new(store.clone()),
                    settings: application::context_settings::ContextSettings::new(store.clone()),
                    packs: application::context::ContextPacks::new(store.clone())
                        .with_routing(routing.clone()),
                    documents: application::graph::prepared_documents(store.clone()),
                    deliveries: application::injection::Deliveries::new(store.clone()),
                    derived: application::claim_suggestions::ClaimSuggestions::new(store.clone()),
                }),
                Some(xemnas_desktop::screens::map::MapServices {
                    graph: application::graph::KnowledgeGraph::new(store.clone()),
                    decisions: application::decisions::Decisions::new(store.clone()),
                    claims: application::claims::Claims::new(store.clone()),
                    relations: application::relation_suggestions::RelationSuggestions::new(
                        store.clone(),
                    ),
                    context: application::claim_suggestions::ClaimSuggestions::new(store.clone()),
                }),
                Some(overview(store)),
            ),
            Err(error) => (Err(error), None, None, None, None, None),
        };
        let view = cx.new(|cx| {
            let mut shell = Shell::<SqliteStore>::new(
                cx,
                projects,
                inbox,
                decisions,
                context,
                map,
                Some(settings),
            );
            if let Some(overview) = overview {
                shell.set_overview(overview, cx);
            }
            if let Some(adoption) = adoption {
                shell.set_adoption(adoption, cx);
            }
            if let Some(approvals) = approvals {
                shell.set_approvals(approvals, cx);
            }
            shell.set_demo(demo);
            if let Some((read, retry)) = capture_progress {
                shell.set_capture_progress(read, retry, cx);
            }
            if let Some(route) = route {
                shell.open_route(route);
            }
            shell.set_backdrop(backdrop != WindowBackgroundAppearance::Opaque);
            shell.set_activity(capture, activity, cx);
            shell
        });
        let focus = view.read(cx).initial_focus(cx);

        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(xemnas_desktop::i18n::app::window_title_projects().into()),
                    // The key change in this pass. The app draws its own
                    // 48 px title row — mark, wordmark, breadcrumb and search —
                    // and the OS was drawing *its* title bar above it, so the
                    // window had two stacked headers: the OS one with the
                    // minimize/maximize/close buttons, then mine directly
                    // beneath it. That double bar is what read as "the header
                    // is separated from the window controls".
                    //
                    // `appears_transparent: true` hides the OS caption bar.
                    // The shell draws its own caption controls in the same
                    // row; GPUI marks their hitboxes as native window areas.
                    appears_transparent: true,
                    ..Default::default()
                }),
                app_id: Some("com.xemnas.desktop".into()),
                // A sized capture checked its size already; its window
                // frame must not push the client area past WxH.
                window_min_size: Some(if requested.is_some() {
                    size(px(960.0), px(640.0))
                } else {
                    size(px(MIN_WINDOW.0), px(MIN_WINDOW.1))
                }),
                // Opaque unless `XEMNAS_BACKDROP` asks for a material.
                window_background: backdrop,
                focus: !background,
                ..Default::default()
            },
            move |window, cx| {
                if !background {
                    window.focus(&focus, cx);
                }
                view.clone()
            },
        );
        if let Err(error) = opened {
            eprintln!("failed to open the xemnas window: {error}");
        }

        if !background {
            cx.activate(true);
        }
    });
}

/// Maps the storage failure to the cause the screen explains; the raw text
/// stays in the variant for the log and "Copy details".
/// The smallest window the app supports (its `window_min_size`).
const MIN_WINDOW: (f32, f32) = (1180.0, 760.0);
/// What `--compact` stands for.
const COMPACT_SIZE: &str = "1180x760";

/// Reads `--size WxH` (whole pixels, at least [`MIN_WINDOW`]).
fn parse_window_size(value: &str) -> Result<(f32, f32), String> {
    let invalid = || format!("--size {value}: expected WxH, such as 1280x800");
    let (width, height) = value.split_once(['x', 'X']).ok_or_else(invalid)?;
    let width: u16 = width.parse().map_err(|_| invalid())?;
    let height: u16 = height.parse().map_err(|_| invalid())?;
    let (width, height) = (f32::from(width), f32::from(height));
    if width < MIN_WINDOW.0 || height < MIN_WINDOW.1 {
        return Err(format!(
            "--size {value}: below the minimum window, {COMPACT_SIZE}"
        ));
    }
    Ok((width, height))
}

fn startup_error(error: StorageError) -> StartupError {
    match error {
        StorageError::Migration(detail) => StartupError::Migration { detail },
        StorageError::Open(detail) => StartupError::CannotOpen { detail },
    }
}

/// Capture aid for the demo only: `XEMNAS_DEMO_STARTUP_ERROR=migration|open`
/// shows the startup error screen so it can be captured without focus.
fn demo_startup_error() -> Option<StartupError> {
    let detail = "demo".to_owned();
    match std::env::var("XEMNAS_DEMO_STARTUP_ERROR").ok()?.as_str() {
        "migration" => Some(StartupError::Migration { detail }),
        "open" => Some(StartupError::CannotOpen { detail }),
        _ => None,
    }
}

/// Capture aid for the demo only: `XEMNAS_DEMO_CAPTURE=listening|unavailable`
/// shows the capture states of Revisão and of the project bar without a
/// real local API; anything else keeps the demo state.
fn demo_capture_status() -> CaptureStatus {
    match std::env::var("XEMNAS_DEMO_CAPTURE").as_deref() {
        Ok("listening") => CaptureStatus::Listening,
        Ok("unavailable") => CaptureStatus::Unavailable,
        _ => CaptureStatus::Demo,
    }
}

/// Analysis use case wired with the concrete stores and provider.
type Analysis = application::analysis::AnalyzeCapture<
    SqliteStore,
    application::profile::FileProfileStore,
    ai_provider::KeyringSecretStore,
    ai_provider::ProviderFactory,
>;

/// Runs one capture analysis and logs only counts, codes and status.
fn analyze_capture(
    analysis: &Analysis,
    record: &application::jobs::JobRecord,
) -> Result<(), application::jobs::JobFailure> {
    use application::analysis::AnalysisOutcome;

    match analysis.run(&record.payload, Some(record.id.clone())) {
        Ok(AnalysisOutcome::Extracted(report)) => {
            tracing::info!(
                candidates = report.candidates,
                inserted = report.inserted,
                operation = "analyze_capture",
                "capture analysis finished"
            );
            Ok(())
        }
        Ok(AnalysisOutcome::Skipped) => {
            tracing::info!(
                operation = "analyze_capture",
                "external extraction blocked: consent missing"
            );
            Ok(())
        }
        Ok(AnalysisOutcome::SetupFailed(error)) => {
            tracing::error!(
                code = error.code(),
                operation = "analyze_capture",
                "the AI provider could not start"
            );
            Err(application::jobs::JobFailure::Failed)
        }
        Err(error) => {
            tracing::error!(
                error = %error,
                operation = "analyze_capture",
                "capture analysis failed"
            );
            Err(error.job_failure())
        }
    }
}

/// `--register-project <dir>`: registers a folder and drains the outbox, so the
/// captures quarantined for it are imported without opening the window.
///
/// A folder that does not exist and one that is already registered both end
/// with code 0 and a clear message: the command is safe to repeat.
fn register_project(directory: Option<&str>) -> i32 {
    let Some(directory) = directory else {
        eprintln!("usage: xemnas --register-project <directory>");
        return 2;
    };
    let paths = application::AppPaths::from_env();
    // With the resident process alive, only it may touch the database: the
    // command asks it through `/v1/projects` instead of opening a second store.
    match acquire_instance_lock(&paths.runtime_dir) {
        Ok(Some(_lock)) => register_project_direct(&paths, directory),
        Ok(None) => match register_running_instance(&paths.runtime_dir, directory) {
            Ok(message) => {
                println!("{message}");
                0
            }
            Err(message) => {
                eprintln!("register-project: {message}");
                1
            }
        },
        Err(error) => {
            eprintln!("register-project: {error}");
            1
        }
    }
}

/// Registers directly in this process; the caller holds the instance lock.
fn register_project_direct(paths: &application::AppPaths, directory: &str) -> i32 {
    let store = match SqliteStore::open(&paths.database) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("register-project: cannot open the database: {error}");
            return 1;
        }
    };
    match register_with_injection(&store, directory) {
        Ok(message) => {
            println!("{message}");
            drain_outbox(&store, &paths.outbox_dir);
            0
        }
        Err(message) => {
            eprintln!("register-project: {message}");
            1
        }
    }
}

/// Registers `directory` and leaves context injection on for the project.
fn register_with_injection(store: &SqliteStore, directory: &str) -> Result<String, String> {
    use application::context_settings::{ContextMode, ContextSettings};
    let projects = application::projects::Projects::new(store.clone());
    match projects.register(directory) {
        Ok(project) => {
            let _ = ContextSettings::new(store.clone()).set(
                project.id().as_str(),
                ContextMode::Inject,
                None,
            );
            Ok(format!("registered {}", project.location()))
        }
        Err(application::projects::ProjectError::AlreadyRegistered) => {
            if let Ok(Some(record)) =
                application::projects::find_project_by_directory(store, directory)
            {
                let _ =
                    ContextSettings::new(store.clone()).set(&record.id, ContextMode::Inject, None);
            }
            Ok(format!("already registered: {directory}"))
        }
        Err(application::projects::ProjectError::InvalidLocation) => {
            Ok(format!("folder does not exist: {directory}"))
        }
        Err(error) => Err(error.to_string()),
    }
}

/// Delegates a registration to the resident process's `/v1/projects` route.
fn register_running_instance(
    runtime_dir: &std::path::Path,
    directory: &str,
) -> Result<String, String> {
    let read = |name: &str| {
        std::fs::read_to_string(runtime_dir.join(name)).map_err(|error| error.to_string())
    };
    let discovery: serde_json::Value =
        serde_json::from_str(&read("discovery.json")?).map_err(|error| error.to_string())?;
    let port = discovery["port"]
        .as_u64()
        .ok_or_else(|| "discovery.json has no port".to_string())?;
    let token = read("api-token")?;
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|error| error.to_string())?;
    let response = client
        .post(format!("http://127.0.0.1:{port}/v1/projects"))
        .bearer_auth(token.trim())
        .json(&serde_json::json!({ "directory": directory }))
        .send()
        .map_err(|error| error.to_string())?;
    let status = response.status();
    let body: serde_json::Value = response.json().unwrap_or_default();
    if status.is_success() {
        body["message"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| "unexpected response from the running app".to_string())
    } else {
        Err(body["error"]
            .as_str()
            .unwrap_or("the running app refused the folder")
            .to_string())
    }
}

/// Imports pending outbox items into the store (MVP-SPEC §7.2).
///
/// The root is `XEMNAS_OUTBOX_DIR` or `<data>/outbox`, matching the adapter.
/// Accepted items are pruned after `XEMNAS_OUTBOX_ACCEPTED_RETENTION_DAYS`
/// (default 7); rejected diagnostics are never pruned here. The report is
/// logged as counts only — filenames and envelope content stay out of the log
/// (PRIV-001).
fn drain_outbox(store: &SqliteStore, root: &std::path::Path) {
    // Accept only a sane day count (1..=3650) and multiply without overflowing,
    // so a hostile environment value can never panic the boot path. Any invalid
    // value falls back to the 7-day default.
    let retention_days: u64 = std::env::var("XEMNAS_OUTBOX_ACCEPTED_RETENTION_DAYS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|days| (1..=3650).contains(days))
        .unwrap_or(7);
    let retention =
        std::time::Duration::from_secs(retention_days.checked_mul(86_400).unwrap_or(7 * 86_400));
    let ingest = application::captures::CaptureIngest::new(store.clone());
    match application::outbox::drain(root, &ingest, retention) {
        Ok(report) => tracing::info!(
            accepted = report.accepted,
            rejected = report.rejected.values().sum::<usize>(),
            pending_remaining = report.pending_remaining,
            sending_recovered = report.sending_recovered,
            pruned = report.pruned,
            operation = "outbox_drain",
            "imported pending captures from the outbox"
        ),
        Err(error) => tracing::error!(
            error = %error,
            operation = "outbox_drain",
            "could not drain the outbox; pending items wait for the next start"
        ),
    }
}

/// Starts the loopback-only local API next to the database (MVP-SPEC §9).
///
/// The runtime directory is the state directory that already holds
/// `app.db`, so `discovery.json` and the per-session token file live with the
/// rest of the app state. Defaults are a 4 MiB body limit and a 5 s request
/// timeout; the token never reaches the UI or the logs.
fn start_local_api(
    store: SqliteStore,
    runtime_dir: &std::path::Path,
    routing: Arc<application::context_routing::RoutingLookup>,
    show: Option<local_api::ShowWindow>,
    register_project: Option<local_api::RegisterProject>,
) -> Result<local_api::RunningApi, local_api::ApiServerError> {
    let use_case = std::sync::Arc::new(application::captures::CaptureIngest::new(store.clone()));
    let mut config = local_api::ApiServerConfig::new(use_case, runtime_dir);
    config.services.context = Some(std::sync::Arc::new(
        application::injection::ContextInjection::new(store.clone())
            .with_routing(Some(routing.clone())),
    ));
    config.services.agent = Some(std::sync::Arc::new(
        application::agent_access::AgentAccess::new(store).with_routing(Some(routing)),
    ));
    config.services.show = show;
    config.services.register_project = register_project;
    local_api::ApiServer::start(config)
}

/// Takes the single-instance lock; `None` means another process owns it.
fn acquire_instance_lock(runtime_dir: &std::path::Path) -> std::io::Result<Option<std::fs::File>> {
    std::fs::create_dir_all(runtime_dir)?;
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(runtime_dir.join("app.lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Asks the resident instance to show its window through its own API.
fn show_running_instance(runtime_dir: &std::path::Path) -> bool {
    let read = |name: &str| std::fs::read_to_string(runtime_dir.join(name)).ok();
    let Some(discovery) = read("discovery.json")
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
    else {
        return false;
    };
    let Some(port) = discovery["port"].as_u64() else {
        return false;
    };
    let Some(token) = read("api-token") else {
        return false;
    };
    let Ok(client) = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(2))
        .build()
    else {
        return false;
    };
    client
        .post(format!("http://127.0.0.1:{port}/v1/app/show"))
        .bearer_auth(token.trim())
        .send()
        .is_ok_and(|response| response.status().is_success())
}

/// Drains the outbox every `XEMNAS_DRAIN_INTERVAL_SECS` (default 10 minutes).
fn spawn_periodic_drain(
    store: SqliteStore,
    outbox: std::path::PathBuf,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let seconds = std::env::var("XEMNAS_DRAIN_INTERVAL_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds >= 5)
            .unwrap_or(10 * 60);
        loop {
            std::thread::sleep(std::time::Duration::from_secs(seconds));
            drain_outbox(&store, &outbox);
        }
    })
}

/// `--autostart on|off|status`: the logon entry of the resident process.
fn autostart(command: Option<&str>) -> i32 {
    const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
    match command.unwrap_or("status") {
        "on" => {
            let Ok(executable) = std::env::current_exe() else {
                eprintln!("autostart: cannot resolve the current executable");
                return 1;
            };
            let value = autostart_value(&executable);
            let status = std::process::Command::new("reg")
                .args([
                    "add", KEY, "/v", "xemnas", "/t", "REG_SZ", "/d", &value, "/f",
                ])
                .status();
            match status {
                Ok(status) if status.success() => {
                    println!("autostart: logon entry set to {value}");
                    0
                }
                _ => {
                    eprintln!("autostart: could not write the logon entry");
                    1
                }
            }
        }
        "off" => {
            let status = std::process::Command::new("reg")
                .args(["delete", KEY, "/v", "xemnas", "/f"])
                .status();
            match status {
                Ok(status) if status.success() => {
                    println!("autostart: logon entry removed");
                    0
                }
                _ => {
                    println!("autostart: there was no logon entry");
                    0
                }
            }
        }
        "status" => {
            let output = std::process::Command::new("reg")
                .args(["query", KEY, "/v", "xemnas"])
                .output();
            match output {
                Ok(output) if output.status.success() => {
                    print!("{}", String::from_utf8_lossy(&output.stdout));
                    0
                }
                _ => {
                    println!("autostart: off");
                    0
                }
            }
        }
        other => {
            eprintln!("autostart: unknown option {other}; use on, off or status");
            2
        }
    }
}

/// The command line stored in the logon entry.
fn autostart_value(executable: &std::path::Path) -> String {
    format!("\"{}\" --background", executable.display())
}

/// Every shortcut of the shell, in precedence order (later wins among equal
/// contexts). A function so the tests can resolve keys without a window.
fn key_bindings() -> Vec<KeyBinding> {
    vec![
        KeyBinding::new("tab", TabNext, None),
        KeyBinding::new("shift-tab", TabPrev, None),
        KeyBinding::new("ctrl-k", TogglePalette, Some("xemnas")),
        KeyBinding::new("ctrl-\\", ToggleFocusMode, Some("xemnas")),
        KeyBinding::new("ctrl-f", FocusSearch, Some("xemnas")),
        // Single-key shortcuts never fire while a text field has focus.
        KeyBinding::new("j", NextItem, Some("xemnas && !SearchField")),
        KeyBinding::new("down", NextItem, Some("xemnas && !SearchField")),
        KeyBinding::new("k", PrevItem, Some("xemnas && !SearchField")),
        KeyBinding::new("up", PrevItem, Some("xemnas && !SearchField")),
        KeyBinding::new("c", ConfirmItem, Some("xemnas && !SearchField")),
        KeyBinding::new("r", RejectItem, Some("xemnas && !SearchField")),
        KeyBinding::new("s", SnoozeItem, Some("xemnas && !SearchField")),
        KeyBinding::new("a", AdjustItem, Some("xemnas && !SearchField")),
        KeyBinding::new("tab", ToggleQueue, Some("ReviewHome")),
        KeyBinding::new("enter", OpenProof, Some("ReviewHome")),
        KeyBinding::new("e", ReviewEffect, Some("xemnas && !SearchField")),
        KeyBinding::new("l", ReviewAccepted, Some("xemnas && !SearchField")),
        KeyBinding::new("d", ReviewToday, Some("xemnas && !SearchField")),
        KeyBinding::new("escape", ReviewClose, Some("xemnas && !SearchField")),
        KeyBinding::new("left", ReviewPrevSource, Some("xemnas && !SearchField")),
        KeyBinding::new("right", ReviewNextSource, Some("xemnas && !SearchField")),
        KeyBinding::new("ctrl-enter", SaveEditor, Some("Editor")),
        KeyBinding::new("ctrl-1", GoReview, Some("xemnas")),
        KeyBinding::new("ctrl-2", GoDecisions, Some("xemnas")),
        KeyBinding::new("ctrl-3", GoContext, Some("xemnas")),
        KeyBinding::new("ctrl-4", GoMap, Some("xemnas")),
        KeyBinding::new("ctrl-0", GoOverview, Some("xemnas")),
        KeyBinding::new("backspace", Backspace, Some("SearchField")),
        KeyBinding::new("delete", Delete, Some("SearchField")),
        KeyBinding::new("left", Left, Some("SearchField")),
        KeyBinding::new("right", Right, Some("SearchField")),
        KeyBinding::new("shift-left", SelectLeft, Some("SearchField")),
        KeyBinding::new("shift-right", SelectRight, Some("SearchField")),
        KeyBinding::new("ctrl-a", SelectAll, Some("SearchField")),
        KeyBinding::new("ctrl-v", Paste, Some("SearchField")),
        KeyBinding::new("ctrl-c", Copy, Some("SearchField")),
        KeyBinding::new("ctrl-x", Cut, Some("SearchField")),
        KeyBinding::new("home", Home, Some("SearchField")),
        KeyBinding::new("end", End, Some("SearchField")),
        KeyBinding::new("escape", Clear, Some("SearchField")),
        // Declared after Clear so the palette closes instead of clearing.
        KeyBinding::new("escape", PaletteClose, Some("Palette > SearchField")),
        KeyBinding::new("escape", PaletteClose, Some("Palette")),
        KeyBinding::new("down", PaletteDown, Some("Palette")),
        KeyBinding::new("up", PaletteUp, Some("Palette")),
        KeyBinding::new("enter", PaletteRun, Some("Palette")),
        KeyBinding::new("ctrl-p", ToggleProjectPicker, Some("xemnas")),
        KeyBinding::new("escape", PickerClose, Some("ProjectPicker > SearchField")),
        KeyBinding::new("escape", PickerClose, Some("ProjectPicker")),
        KeyBinding::new("down", PickerDown, Some("ProjectPicker")),
        KeyBinding::new("up", PickerUp, Some("ProjectPicker")),
        KeyBinding::new("enter", PickerRun, Some("ProjectPicker")),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The action a key fires with focus inside `contexts` (root first).
    fn fired(keymap: &gpui::Keymap, key: &str, contexts: &[&str]) -> Box<dyn gpui::Action> {
        let stack: Vec<gpui::KeyContext> = contexts
            .iter()
            .map(|context| gpui::KeyContext::parse(context).unwrap())
            .collect();
        let (bindings, _) =
            keymap.bindings_for_input(&[gpui::Keystroke::parse(key).unwrap()], &stack);
        bindings
            .first()
            .unwrap_or_else(|| panic!("{key} fires nothing in {contexts:?}"))
            .action()
            .boxed_clone()
    }

    /// Without the projects column (lote 2, §2.1) the project list, its
    /// filter, Abrir pasta and the properties live in the crumb's picker and
    /// the palette, reached from any window width by these keys.
    #[test]
    fn project_actions_stay_reachable_without_the_column() {
        let keymap = gpui::Keymap::new(key_bindings());
        let shell = ["xemnas"];
        let picker = ["xemnas", "ProjectPicker"];
        let filter = ["xemnas", "ProjectPicker", "SearchField"];
        assert!(fired(&keymap, "ctrl-p", &shell).partial_eq(&ToggleProjectPicker));
        assert!(fired(&keymap, "ctrl-k", &shell).partial_eq(&TogglePalette));
        assert!(fired(&keymap, "down", &filter).partial_eq(&PickerDown));
        assert!(fired(&keymap, "up", &filter).partial_eq(&PickerUp));
        assert!(fired(&keymap, "enter", &filter).partial_eq(&PickerRun));
        assert!(fired(&keymap, "escape", &filter).partial_eq(&PickerClose));
        assert!(fired(&keymap, "escape", &picker).partial_eq(&PickerClose));
    }

    #[test]
    fn window_size_parses_and_respects_the_minimum() {
        assert_eq!(parse_window_size("1280x800"), Ok((1280.0, 800.0)));
        assert_eq!(parse_window_size(COMPACT_SIZE), Ok(MIN_WINDOW));
        for invalid in [
            "0x1", "abc", "1179x760", "1180x759", "1280x", "x800", "-1x800",
        ] {
            assert!(parse_window_size(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn the_autostart_entry_quotes_the_executable_and_runs_in_background() {
        let value = autostart_value(std::path::Path::new(r"C:\Program Files\xemnas\xemnas.exe"));
        assert_eq!(
            value,
            r#""C:\Program Files\xemnas\xemnas.exe" --background"#
        );
    }

    #[test]
    fn a_second_instance_cannot_take_the_lock() {
        let directory =
            std::env::temp_dir().join(format!("xemnas-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        let first = acquire_instance_lock(&directory)
            .expect("first")
            .expect("the first instance locks");
        assert!(
            acquire_instance_lock(&directory).expect("second").is_none(),
            "a second handle must not lock the same file"
        );
        drop(first);
        assert!(acquire_instance_lock(&directory)
            .expect("after release")
            .is_some());
        let _ = std::fs::remove_dir_all(&directory);
    }

    #[test]
    fn storage_failures_map_to_their_startup_cause() {
        let migration = startup_error(StorageError::Migration("table x already exists".into()));
        assert!(matches!(migration, StartupError::Migration { .. }));
        assert!(migration.detail().contains("table x already exists"));
        let open = startup_error(StorageError::Open("denied".into()));
        assert!(matches!(open, StartupError::CannotOpen { .. }));
    }

    #[test]
    fn refresh_rounds_are_fair_and_track_membership_changes() {
        let ids: Vec<_> = (0..130).map(|id| format!("{id:03}")).collect();
        let mut cursor = None;
        let mut seen = std::collections::BTreeSet::new();
        for _ in 0..3 {
            let batch = refresh_batch(ids.clone(), &mut cursor);
            assert_eq!(batch.len(), 64);
            seen.extend(batch);
        }
        assert_eq!(seen.len(), 130);
        cursor = Some("063".into());
        let mut changed = ids;
        changed.retain(|id| id != "063");
        changed.push("063-new".into());
        assert_eq!(refresh_batch(changed, &mut cursor)[0], "063-new");
        assert!(refresh_batch(Vec::new(), &mut cursor).is_empty());
    }

    #[test]
    fn local_worker_does_not_claim_slow_remote_jobs() {
        let store = SqliteStore::open(":memory:").unwrap();
        let mut remote = application::jobs::Jobs::new(store.clone());
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        remote.register(
            application::jobs::ANALYZE_CAPTURE_KIND,
            Arc::new(move |_| {
                started_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                Ok(())
            }),
        );
        remote
            .enqueue(application::jobs::ANALYZE_CAPTURE_KIND, "slow", true)
            .unwrap();
        let local = observation_jobs(store);
        remote.recover().unwrap();
        assert!(local.run_next().unwrap().is_none());
        let remote_worker = remote.spawn_workers(1);
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        local
            .enqueue(
                application::observations::refresh::REFRESH_OBSERVATIONS_KIND,
                "removed-project",
                true,
            )
            .unwrap();
        let outcome = local.run_next().unwrap().unwrap();
        assert_eq!(
            outcome.kind,
            application::observations::refresh::REFRESH_OBSERVATIONS_KIND
        );
        let local_worker = local.spawn_workers(1);
        remote_worker.stop();
        local_worker.stop();
        release_tx.send(()).unwrap();
        remote_worker.join().unwrap();
        local_worker.join().unwrap();
    }

    #[test]
    fn reconciler_shutdown_interrupts_cadence() {
        let profile =
            std::env::temp_dir().join(format!("xemnas-reconciler-{}.json", std::process::id()));
        let reconciler = ObservationReconciler::spawn(
            SqliteStore::open(":memory:").unwrap(),
            ai_settings(&profile),
        );
        let started = std::time::Instant::now();
        reconciler.stop();
        reconciler.thread.join().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn smoke() {
        assert_eq!(env!("CARGO_PKG_NAME"), "desktop-gpui");
    }
}
