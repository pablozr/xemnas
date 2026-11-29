//! Desktop navigation between tracked projects and the candidate reading Inbox.

use application::decisions::{DecisionStore, Decisions};
use application::export::Export;
use application::graph::KnowledgeGraph;
use application::inbox::{Inbox, InboxStore};
use application::jobs::JobSummary;
use application::overview::OverviewApi;
use application::projects::{ProjectRepository, Projects};
use application::relation_suggestions::RelationSuggestionStore;
use application::relations::DecisionRelations;
use application::review_exception::ReviewExceptionStore;
use gpui::prelude::*;
use gpui::{
    actions, deferred, div, px, AnimationExt, App, BoxShadow, Context, ElementId, Entity,
    FocusHandle, Focusable, Render, Role, SpringAnimation, Subscription, Window, WindowControlArea,
};
use std::sync::Arc;

use crate::fonts::{app_icon, wordmark};
use crate::i18n::app as t;
use crate::i18n::settings::settings_at;
use crate::palette::{self, PaletteItem};
use crate::screens::assistant::{AssistantGo, AssistantScreen, AssistantToggled, Briefing};
use crate::screens::context::{ContextScreen, ContextServices, ContextStores, OpenDecision};
use crate::screens::decisions::DecisionsScreen;
use crate::screens::inbox::{InboxScreen, OpenDecisions, OpenDiagnostics, ReviewView};
use crate::screens::map::OpenSuggestions;
use crate::screens::map::{MapPage, MapScreen, MapServices};
use crate::screens::overview::OverviewScreen;
use crate::screens::projects::{
    PickerKey, ProjectChanged, ProjectPropertiesRequested, ProjectsScreen,
};
use crate::screens::settings::{CloseSettings, SettingsScreen, SettingsSection, SettingsServices};
use crate::startup_error::{self, StartupError};
use crate::ui::controls::icon_action;
use crate::ui::glass::focus_ring;
use crate::ui::icons::{icon, IconName};
use crate::ui::motion::glide::SlideIndicator;
use crate::ui::motion::{menu_in, menu_out};
use crate::ui::patterns::{
    count_chip, fade_in, kbd, section_label, toast, track_hover, wrap_step, TOAST_DURATION,
};
use crate::ui::popup::{reap, Popup};
use crate::ui::search_field::{SearchChanged, SearchField};
use crate::ui::theme::{text_style, Backdrop, Theme, ThemeMode};
use crate::ui::tokens::MotionTokens;
use crate::ui::tokens::{ControlSize, SpacingScale, TypeScale};
use crate::ui::tooltip::tooltip;

actions!(
    xemnas,
    [
        /// Focuses the next control.
        TabNext,
        /// Focuses the previous control.
        TabPrev,
        /// Focuses the current destination's search field.
        FocusSearch,
        /// Selects the next item of the current list.
        NextItem,
        /// Selects the previous item of the current list.
        PrevItem,
        /// Confirms the candidate being read.
        ConfirmItem,
        /// Rejects the candidate being read.
        RejectItem,
        /// Snoozes or resumes the candidate being read.
        SnoozeItem,
        /// Opens the adjust form for the candidate being read.
        AdjustItem,
        /// Submits the open editor with its primary action.
        SaveEditor,
        /// Opens the proof of the candidate being read.
        OpenProof,
        /// Opens or closes the queue over the ticket.
        ToggleQueue,
        /// Opens what changes if the candidate is confirmed.
        ReviewEffect,
        /// Opens what the AI accepted.
        ReviewAccepted,
        /// Opens Decisões from the empty queue.
        ReviewToday,
        /// Closes the proof, the effect or the queue.
        ReviewClose,
        /// Shows the previous source of the proof.
        ReviewPrevSource,
        /// Shows the next source of the proof.
        ReviewNextSource,
        /// Opens Revisão.
        GoReview,
        /// Opens Decisões.
        GoDecisions,
        /// Opens Contexto.
        GoContext,
        /// Opens Mapa.
        GoMap,
        /// Opens Visão.
        GoOverview,
        /// Opens or closes the command palette.
        TogglePalette,
        /// Hides or shows the status bar (focus mode).
        ToggleFocusMode,
        /// Moves the palette highlight down.
        PaletteDown,
        /// Moves the palette highlight up.
        PaletteUp,
        /// Runs the highlighted palette item.
        PaletteRun,
        /// Closes the palette.
        PaletteClose,
        /// Opens or closes the project picker under the crumb.
        ToggleProjectPicker,
        /// Moves the project picker's highlight down.
        PickerDown,
        /// Moves the project picker's highlight up.
        PickerUp,
        /// Switches to the highlighted project.
        PickerRun,
        /// Closes the project picker.
        PickerClose
    ]
);

/// What the popover under the project crumb shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectPopover {
    /// The project picker: filter, list, Abrir pasta.
    Picker,
    /// One project's properties and removal.
    Properties,
}

/// Height of the custom title bar (brand, theme and caption controls).
const TITLE_BAR_HEIGHT: f32 = 40.0;
/// Height of the project bar that carries the breadcrumb and destinations.
const PROJECT_BAR_HEIGHT: f32 = 44.0;
/// Height of the status bar at the foot of the window (mascot dock + status).
const STATUS_BAR_HEIGHT: f32 = 48.0;
/// Grain tiles laid over a background: enough for a 4K-wide window.
const GRAIN_TILES: usize = 16 * 10;
/// How long the opening mark stays, its fade included.
const OPENING: std::time::Duration = std::time::Duration::from_millis(650);
/// The project's destinations, in the order the tab row shows them.
const TAB_ORDER: [Destination; 5] = [
    Destination::Overview,
    Destination::Review,
    Destination::Decisions,
    Destination::Context,
    Destination::Map,
];

/// Whether captures from the OpenCode adapter can reach this app right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureStatus {
    /// The loopback API is listening.
    Listening,
    /// The API could not start; captures wait in the adapter's outbox.
    Unavailable,
    /// Sample data: no integrations run.
    Demo,
}

/// Reads the current background work. Called off the UI thread.
pub type ActivitySource = Arc<dyn Fn() -> Option<JobSummary> + Send + Sync>;

/// How often the status line re-reads the jobs table.
const ACTIVITY_POLL: std::time::Duration = std::time::Duration::from_secs(5);

/// The use cases the Decisões screen is mounted with.
pub type DecisionsServices<R> = (
    Decisions<R>,
    Export<R>,
    DecisionRelations<R>,
    KnowledgeGraph<R>,
);

/// What a palette item does.
#[derive(Clone, Debug)]
enum Command {
    KnowledgeReview,
    /// Decisões narrowed to a part, or (`None`) with the menu of parts open.
    DecisionsByPart(Option<String>),
    Go(Destination),
    Project(String),
    Candidate(String),
    Decision(String),
    /// A page of the Mapa (overview, file lens, timeline).
    MapPage(MapPage),
    /// A component or technology of the Mapa, by id.
    MapEntity(String),
    ProjectPanel,
    OpenFolder,
    ToggleTheme,
    OpenSettings,
    SettingsAt(SettingsSection),
    Assistant,
    FocusMode,
}

/// Where `Ctrl F` puts the cursor: the Decisões and the Mapa have their own
/// search; everywhere else it is the Revisão's.
fn search_target(destination: Destination) -> Destination {
    match destination {
        Destination::Decisions | Destination::Map => destination,
        _ => Destination::Review,
    }
}

/// The palette's Mapa group: its pages, then every component and
/// technology (id, name, glyph).
fn map_palette_items(entities: Vec<(String, String, IconName)>) -> Vec<PaletteItem<Command>> {
    let pages = MapPage::ALL.into_iter().map(|page| PaletteItem {
        group: t::nav_map(),
        label: page.label().to_owned(),
        detail: None,
        glyph: page.glyph(),
        shortcut: None,
        command: Command::MapPage(page),
    });
    let entities = entities.into_iter().map(|(id, name, glyph)| PaletteItem {
        group: t::nav_map(),
        label: name,
        detail: None,
        glyph,
        shortcut: None,
        command: Command::MapEntity(id),
    });
    pages.chain(entities).collect()
}

fn context_surface_visible(destination: Destination, settings_open: bool) -> bool {
    destination == Destination::Context && !settings_open
}

/// A picker row's `⋯` asks for that project's properties: the popover turns
/// from the picker into the properties panel (where its purge lives).
fn project_properties_requested(panel: &mut Popup<ProjectPopover>) {
    if let Some(popover) = panel.open_mut() {
        *popover = ProjectPopover::Properties;
    }
}

/// The open palette: its query field and highlighted row.
struct Palette {
    field: Entity<SearchField>,
    highlighted: usize,
    _subscription: Subscription,
}

/// Rows shown at once before the palette scrolls.
const PALETTE_MAX_HEIGHT: f32 = 380.0;

/// What the Revisão is showing: the candidates, or the suggested ties the
/// map derives (one place to act on everything waiting for a person).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReviewTab {
    Candidates,
    Ties,
}

/// The places a selected project can be read from. Its properties are not a
/// destination: they open in the panel under the project name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Destination {
    Review,
    Decisions,
    Context,
    Map,
    Overview,
}

impl Destination {
    fn index(self) -> usize {
        match self {
            Self::Review => 0,
            Self::Decisions => 1,
            Self::Context => 2,
            Self::Map => 3,
            Self::Overview => 4,
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::Review => "nav-inbox",
            Self::Decisions => "nav-decisions",
            Self::Context => "nav-context",
            Self::Map => "nav-map",
            Self::Overview => "nav-overview",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Review => t::nav_review(),
            Self::Decisions => t::nav_decisions(),
            Self::Context => t::nav_context(),
            Self::Map => t::nav_map(),
            Self::Overview => t::nav_overview(),
        }
    }

    fn glyph(self) -> IconName {
        match self {
            Self::Review => IconName::Inbox,
            Self::Decisions => IconName::Decision,
            Self::Context => IconName::Layers,
            Self::Map => IconName::Graph,
            Self::Overview => IconName::Compass,
        }
    }

    fn shortcut(self) -> &'static str {
        match self {
            Self::Review => "Ctrl 1",
            Self::Decisions => "Ctrl 2",
            Self::Context => "Ctrl 3",
            Self::Map => "Ctrl 4",
            Self::Overview => "Ctrl 0",
        }
    }
}

/// Persistent product screens with contextual search and native window controls.
pub struct Shell<
    R: ProjectRepository
        + InboxStore
        + ReviewExceptionStore
        + DecisionStore
        + ContextStores
        + RelationSuggestionStore
        + application::jobs::JobRepository,
> {
    theme: Theme,
    focus: FocusHandle,
    search: Entity<SearchField>,
    _search_subscription: Subscription,
    _project_subscription: Option<Subscription>,
    /// A picker row's `⋯` turns the popover into that project's properties.
    _properties_subscription: Option<Subscription>,
    _inbox_subscription: Option<Subscription>,
    _inbox_opens: Option<Subscription>,
    _inbox_diagnostics: Option<Subscription>,
    _inbox_today: Option<Subscription>,
    projects: Option<Entity<ProjectsScreen<R>>>,
    /// Why there is no database, when the app started without one.
    startup_error: Option<StartupError>,
    /// The "Details copied" toast of the startup error screen.
    startup_notice: Option<String>,
    inbox: Option<Entity<InboxScreen<R>>>,
    decisions: Option<Entity<DecisionsScreen<R>>>,
    settings: Option<Entity<SettingsScreen>>,
    _settings_subscription: Option<Subscription>,
    settings_open: bool,
    settings_focus: FocusHandle,
    destination: Destination,
    destination_focus: [FocusHandle; 5],
    context: Option<Entity<ContextScreen<R>>>,
    _context_subscription: Option<Subscription>,
    map: Option<Entity<MapScreen<R>>>,
    _map_subscription: Option<Subscription>,
    _map_suggestions: Option<Subscription>,
    /// Which list the Revisão shows.
    review_tab: ReviewTab,
    /// Parks the motion loops while the window is not focused.
    _activation: Option<Subscription>,
    overview: Option<Entity<OverviewScreen>>,
    _overview_subscriptions: Vec<Subscription>,
    /// Destination tab under the pointer, driving the hover spring.
    hovered_tab: Option<Destination>,
    theme_focus: FocusHandle,
    project_focus: FocusHandle,
    /// The popover under the breadcrumb: the picker or a project's properties.
    project_panel: Popup<ProjectPopover>,
    /// The quick theme menu under the title bar's contrast button.
    theme_menu: Popup<()>,
    /// Focus mode: the status bar folded away.
    focus_mode: bool,
    /// How many times focus mode was toggled: 0 draws the status bar still
    /// (no slide on launch); each toggle keys a fresh slide.
    focus_toggles: u32,
    /// When the window opened, for the brief opening mark.
    opened_at: std::time::Instant,
    opening_scheduled: bool,
    /// The selected destination's background, gliding between tabs.
    tab_indicator: SlideIndicator,
    demo: bool,
    palette: Popup<Palette>,
    capture: Option<CaptureStatus>,
    activity: Option<JobSummary>,
    /// Whether the window was opened over a system material (Mica/Acrylic).
    backdrop: bool,
    /// Demo-only destination to open once projects load (`--open`).
    route: Option<String>,
    /// Xemnas, the mascot docked in the status bar, and its panel.
    assistant: Entity<AssistantScreen>,
    _assistant_subscription: Subscription,
    _assistant_toggled: Subscription,
    /// Where the assistant asked to go; followed on the next render, which
    /// has the window the switch needs.
    pending_go: Option<String>,
    /// Whether the review surface should take the keyboard on the next paint
    /// (a project was picked while Revisão is open).
    focus_review: bool,
}

impl<
        R: ProjectRepository
            + InboxStore
            + ReviewExceptionStore
            + DecisionStore
            + ContextStores
            + RelationSuggestionStore
            + application::jobs::JobRepository,
    > Shell<R>
{
    /// Mounts both use cases once, retaining their state across navigation.
    pub fn new(
        cx: &mut Context<Self>,
        projects: Result<Projects<R>, StartupError>,
        inbox: Option<Inbox<R>>,
        decisions: Option<DecisionsServices<R>>,
        context: Option<ContextServices<R>>,
        map: Option<MapServices<R>>,
        settings: Option<SettingsServices>,
    ) -> Self {
        let (screen, startup_error) = match projects {
            Ok(projects) => {
                let screen = cx.new(|cx| ProjectsScreen::new(cx, projects));
                screen.update(cx, |screen, cx| screen.start(cx, ""));
                (Some(screen), None)
            }
            Err(error) => {
                tracing::error!(
                    error = %error.detail(),
                    operation = "open_database",
                    "could not open projects database"
                );
                (None, Some(error))
            }
        };
        let search = cx.new(SearchField::new);
        search.update(cx, |search, cx| {
            search.set_context(t::filter_candidates(), cx)
        });
        let assistant = cx.new(AssistantScreen::new);
        let assistant_subscription =
            cx.subscribe(&assistant, |shell, _, event: &AssistantGo, cx| {
                shell.pending_go = Some(event.0.route().to_owned());
                cx.notify();
            });
        let assistant_toggled =
            cx.subscribe(&assistant, |_, _, _: &AssistantToggled, cx| cx.notify());
        let search_subscription = cx.subscribe(&search, |shell, _, event: &SearchChanged, cx| {
            if shell.destination == Destination::Review {
                if let Some(screen) = &shell.inbox {
                    screen.update(cx, |screen, cx| screen.set_query(&event.0, cx));
                }
            }
        });
        let properties_subscription = screen.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, _: &ProjectPropertiesRequested, cx| {
                project_properties_requested(&mut shell.project_panel);
                cx.notify();
            })
        });
        let project_subscription = screen.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, event: &ProjectChanged, cx| {
                if let Some(settings) = &shell.settings {
                    settings.update(cx, |settings, cx| {
                        settings.set_progress_project(
                            event
                                .0
                                .as_ref()
                                .map(|project| project.id().as_str().to_owned()),
                            cx,
                        )
                    });
                }
                shell.focus_review = shell.destination == Destination::Review;
                if let Some(inbox) = &shell.inbox {
                    inbox.update(cx, |inbox, cx| {
                        inbox.set_project(
                            event
                                .0
                                .as_ref()
                                .map(|project| project.id().as_str().to_owned()),
                            cx,
                        );
                    });
                }
                if let Some(context) = &shell.context {
                    let project = event
                        .0
                        .as_ref()
                        .map(|project| project.id().as_str().to_owned());
                    context.update(cx, |screen, cx| screen.set_project(project, cx));
                }
                if let Some(map) = &shell.map {
                    let project = event
                        .0
                        .as_ref()
                        .map(|project| project.id().as_str().to_owned());
                    map.update(cx, |screen, cx| screen.set_project(project, cx));
                }
                if let Some(overview) = &shell.overview {
                    let project = event
                        .0
                        .as_ref()
                        .map(|project| project.id().as_str().to_owned());
                    let name = event
                        .0
                        .as_ref()
                        .map(|project| project.name().to_owned())
                        .unwrap_or_default();
                    overview.update(cx, |screen, cx| {
                        screen.set_name(&name);
                        screen.set_project(project, cx);
                    });
                }
                if let Some(decisions) = &shell.decisions {
                    decisions.update(cx, |screen, cx| {
                        screen.set_project(
                            event
                                .0
                                .as_ref()
                                .map(|project| project.id().as_str().to_owned()),
                            cx,
                        )
                    });
                }
                if shell.destination == Destination::Review {
                    shell.search.update(cx, |search, cx| {
                        search.set_context(t::filter_candidates(), cx)
                    });
                }
                shell.dismiss_project_panel(cx);
                cx.notify();
            })
        });
        let inbox = inbox.map(|inbox| {
            cx.new(|cx| {
                let mut screen = InboxScreen::new(cx, inbox);
                screen.attach_search(search.clone());
                screen
            })
        });
        let inbox_subscription = inbox
            .as_ref()
            .map(|screen| cx.observe(screen, |_, _, cx| cx.notify()));
        let inbox_opens = inbox.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, event: &OpenDecision, cx| {
                shell.show_decision(event.0.clone(), cx)
            })
        });
        let inbox_diagnostics = inbox.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, _: &OpenDiagnostics, cx| {
                shell.open_settings_at(SettingsSection::Diagnostics, cx)
            })
        });
        let inbox_today = inbox.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, _: &OpenDecisions, cx| {
                shell.show_decisions(cx)
            })
        });
        let decisions = decisions.map(|(decisions, export, relations, graph)| {
            cx.new(|cx| DecisionsScreen::new(cx, decisions, export, relations, graph))
        });
        let context = context.map(|services| cx.new(|cx| ContextScreen::new(cx, services)));
        let context_subscription = context.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, event: &OpenDecision, cx| {
                shell.show_decision(event.0.clone(), cx)
            })
        });
        let map = map.map(|services| cx.new(|cx| MapScreen::new(cx, services)));
        let map_subscription = map.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, event: &OpenDecision, cx| {
                shell.show_decision(event.0.clone(), cx)
            })
        });
        let map_suggestions = map.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, _: &OpenSuggestions, cx| {
                shell.show_ties(cx)
            })
        });
        let settings = settings.map(|services| cx.new(|cx| SettingsScreen::new(cx, services)));
        let settings_subscription = settings.as_ref().map(|screen| {
            cx.subscribe(screen, |shell, _, _: &CloseSettings, cx| {
                shell.settings_open = false;
                cx.notify();
            })
        });
        Self {
            theme: Theme::quiet_glass(),
            focus: cx.focus_handle(),
            search: search.clone(),
            _activation: None,
            _search_subscription: search_subscription,
            _project_subscription: project_subscription,
            _properties_subscription: properties_subscription,
            _inbox_subscription: inbox_subscription,
            _inbox_opens: inbox_opens,
            _inbox_diagnostics: inbox_diagnostics,
            _inbox_today: inbox_today,
            projects: screen,
            inbox,
            decisions,
            settings,
            _settings_subscription: settings_subscription,
            settings_open: false,
            settings_focus: cx.focus_handle().tab_stop(true),
            destination: Destination::Review,
            destination_focus: [
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
            ],
            context,
            _context_subscription: context_subscription,
            map,
            _map_subscription: map_subscription,
            _map_suggestions: map_suggestions,
            review_tab: ReviewTab::Candidates,
            overview: None,
            _overview_subscriptions: Vec::new(),
            hovered_tab: None,
            theme_focus: cx.focus_handle().tab_stop(true),
            project_focus: cx.focus_handle().tab_stop(true),
            project_panel: Popup::default(),
            theme_menu: Popup::default(),
            focus_mode: false,
            focus_toggles: 0,
            opened_at: std::time::Instant::now(),
            opening_scheduled: false,
            tab_indicator: SlideIndicator::default(),
            demo: false,
            palette: Popup::default(),
            capture: None,
            activity: None,
            backdrop: false,
            route: None,
            assistant,
            _assistant_subscription: assistant_subscription,
            _assistant_toggled: assistant_toggled,
            pending_go: None,
            focus_review: false,
            startup_error,
            startup_notice: None,
        }
    }

    /// Shows capture and background-job status under the project list and
    /// keeps it current by re-reading `source` every few seconds.
    pub fn set_activity(
        &mut self,
        capture: CaptureStatus,
        source: Option<ActivitySource>,
        cx: &mut Context<Self>,
    ) {
        self.capture = Some(capture);
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |inbox, _| inbox.set_capture(capture));
        }
        let Some(source) = source else {
            return;
        };
        cx.spawn(async move |this, cx| loop {
            let read = source.clone();
            let summary = cx.background_executor().spawn(async move { read() }).await;
            if this
                .update(cx, |shell, cx| {
                    // Counts can stay equal while individual jobs finish or start.
                    if shell.settings_open {
                        if let Some(settings) = &shell.settings {
                            settings.update(cx, |settings, cx| settings.poll_visible(cx));
                        }
                    } else if shell.destination == Destination::Review {
                        if let Some(inbox) = &shell.inbox {
                            inbox.update(cx, |inbox, cx| inbox.poll_visible(cx));
                        }
                    }
                    if shell.activity != summary {
                        shell.activity = summary;
                        cx.notify();
                    }
                })
                .is_err()
            {
                break;
            }
            cx.background_executor().timer(ACTIVITY_POLL).await;
        })
        .detach();
    }

    /// Injects capture destination reads and backend-authorized retry actions.
    pub fn set_capture_progress(
        &mut self,
        read: crate::screens::inbox::ProgressRead,
        retry: crate::screens::inbox::ProgressRetry,
        cx: &mut Context<Self>,
    ) {
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |inbox, _| inbox.set_progress(read.clone()));
        }
        if let Some(settings) = &self.settings {
            settings.update(cx, |settings, cx| {
                settings.set_capture_progress(read, retry, cx)
            });
        }
    }

    /// The status line at the right of the status bar: whether captures
    /// arrive and what the extractor is doing. Only real states, never a
    /// guess. The label truncates on narrow windows; the tooltip keeps it whole.
    fn status_line(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let theme = self.theme;
        let capture = self.capture?;
        let (dot, label, hint) = match capture {
            CaptureStatus::Listening => (
                theme.colors.status_success(),
                t::capture_active(),
                t::capture_active_hint(),
            ),
            CaptureStatus::Unavailable => (
                theme.colors.status_warning(),
                t::capture_unavailable(),
                t::capture_unavailable_hint(),
            ),
            CaptureStatus::Demo => (
                theme.colors.status_info(),
                t::demo_status(),
                t::demo_status_hint(),
            ),
        };
        let summary = self.activity.unwrap_or_default();
        let working = summary.queued + summary.running;
        Some(
            text_style(div(), TypeScale::META)
                .id("activity-status")
                .min_w(px(0.0))
                .h(px(ControlSize::MD))
                .px(px(SpacingScale::S2))
                .flex()
                .items_center()
                .gap(px(SpacingScale::S2))
                .rounded(theme.radius.control())
                .text_color(theme.colors.text_muted())
                .role(Role::Button)
                .aria_label(t::open_details(label))
                .tooltip(tooltip(format!("{label} — {hint}"), None))
                .when(self.settings.is_some(), |line| {
                    let hover = theme.colors.glass_fill_medium();
                    let section = if summary.failed > 0 {
                        SettingsSection::Diagnostics
                    } else {
                        SettingsSection::OpenCode
                    };
                    line.cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.open_settings_at(section, cx)),
                        )
                })
                .child(div().size(px(6.0)).flex_none().rounded_full().bg(dot))
                .child(div().min_w(px(0.0)).truncate().child(label))
                .when(working > 0, |line| {
                    line.child(icon(
                        IconName::Activity,
                        12.0,
                        theme.colors.accent_default(),
                    ))
                    .child(div().flex_none().child(t::extracting(working)))
                })
                .when(summary.failed > 0, |line| {
                    line.child(
                        div()
                            .flex_none()
                            .text_color(theme.colors.status_danger())
                            .child(t::failures(summary.failed)),
                    )
                })
                .into_any_element(),
        )
    }

    /// The 48 px bar at the foot of the window: the mascot dock at the left,
    /// the status line at the right. It folds away in focus mode: the outer
    /// height slides, the bar inside keeps its height.
    fn status_bar(&self, status: Option<gpui::AnyElement>, theme: &Theme) -> gpui::AnyElement {
        let bar = div()
            .h(px(STATUS_BAR_HEIGHT))
            .w_full()
            .px(px(SpacingScale::S3))
            .flex()
            .items_center()
            .gap(px(SpacingScale::S3))
            .bg(theme.colors.pane())
            .border_t_1()
            .border_color(theme.colors.hairline_divider())
            .child(self.assistant.clone())
            .child(div().flex_1())
            .children(status);
        let (from, to) = if self.focus_mode {
            (STATUS_BAR_HEIGHT, 0.0)
        } else {
            (0.0, STATUS_BAR_HEIGHT)
        };
        let outer = div()
            .id("status-bar")
            .w_full()
            .flex_none()
            .overflow_hidden()
            .h(px(to))
            .child(bar);
        if self.focus_toggles == 0 {
            outer.into_any_element()
        } else {
            outer
                .with_animation(
                    ElementId::Name(format!("status-bar-fold-{}", self.focus_toggles).into()),
                    crate::ui::motion::spec::FOLD.animation(),
                    move |outer, t| outer.h(px(from + (to - from) * t)),
                )
                .into_any_element()
        }
    }

    /// The pill at the right of the project bar: shown only when the capture
    /// of the project needs a look (stalled, stopped or failed analyses). It
    /// reads what Review last read, so no new poll runs for it.
    fn capture_pill(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        use crate::i18n::inbox_ticket as tt;
        use crate::screens::capture_health::{pill_kind, PillKind};
        use crate::ui::tokens::tint;

        let theme = self.theme;
        let view = self.inbox.as_ref()?.read(cx).capture_view()?;
        let kind = pill_kind(&view)?;
        let (color, fill, label) = match kind {
            PillKind::Stale => (
                theme.colors.status_warning(),
                0.12,
                tt::capture_pill_stale().to_owned(),
            ),
            PillKind::Stopped => (
                theme.colors.status_warning(),
                0.12,
                tt::capture_pill_stopped().to_owned(),
            ),
            PillKind::Failed => (
                theme.colors.status_danger(),
                0.10,
                tt::capture_pill_failed(view.failed),
            ),
        };
        let failed = (view.failed > 0).then(|| tt::capture_not_analysed(view.failed));
        // Stale and stopped carry their own copy; failures alone say only that.
        let (title, hint) = match (view.warning(), failed) {
            (Some((title, body)), Some(failed)) => (title, format!("{body}\n{failed}")),
            (Some((title, body)), None) => (title, body.to_owned()),
            (None, failed) => {
                let failed = failed.unwrap_or_default();
                (failed.clone(), failed)
            }
        };
        Some(
            text_style(div(), TypeScale::LABEL)
                .id("capture-pill")
                .flex_none()
                .h(px(ControlSize::SM))
                .px(px(SpacingScale::S3))
                .flex()
                .items_center()
                .gap(px(SpacingScale::S2))
                .rounded_full()
                .bg(tint(color, fill))
                .text_color(color)
                .role(Role::Button)
                .aria_label(title)
                .tooltip(tooltip(hint, None))
                .cursor_pointer()
                .hover(|style| style.opacity(0.85))
                .focus_visible(focus_ring(&theme))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.open_settings_at(SettingsSection::Diagnostics, cx)
                }))
                .child(div().size(px(6.0)).flex_none().rounded_full().bg(color))
                .child(label)
                .into_any_element(),
        )
    }

    /// Records that the window has a system material behind it.
    pub fn set_backdrop(&mut self, backdrop: bool) {
        self.backdrop = backdrop;
    }

    /// Lets Revisão run the automatic approval and show what it did.
    pub fn set_approvals(
        &mut self,
        approvals: Arc<dyn application::auto_approval::ApprovalsApi>,
        cx: &mut Context<Self>,
    ) {
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |screen, cx| screen.set_approvals(approvals, cx));
        }
    }

    /// Lets Revisão confirm candidates together with their ties on the map.
    pub fn set_adoption(
        &mut self,
        adoption: Arc<dyn application::adoption::AdoptionApi>,
        cx: &mut Context<Self>,
    ) {
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |screen, _| screen.set_adoption(adoption));
        }
    }

    /// Mounts Visão over its use case; without one the destination stays
    /// empty, like the others when the database fails.
    pub fn set_overview(&mut self, api: Arc<dyn OverviewApi>, cx: &mut Context<Self>) {
        let screen = cx.new(|_| OverviewScreen::new(api));
        self._overview_subscriptions = vec![cx
            .subscribe(&screen, |shell, _, event: &OpenDecision, cx| {
                shell.show_decision(event.0.clone(), cx)
            })];
        let project = self
            .projects
            .as_ref()
            .and_then(|projects| projects.read(cx).selected_project())
            .map(|project| project.id().as_str().to_owned());
        screen.update(cx, |screen, cx| screen.set_project(project, cx));
        self.overview = Some(screen);
    }

    /// Opens `<destination>[:<view>]` on the first demo project once the
    /// list loads, so captures reach a screen without clicks or focus.
    pub fn open_route(&mut self, route: String) {
        self.route = Some(route);
    }

    fn follow_route(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(projects) = self.projects.clone() else {
            return;
        };
        let Some(project) = projects
            .read(cx)
            .palette_projects()
            .into_iter()
            .map(|(id, _, _)| id)
            .find(|id| id == "demo-xemnas")
        else {
            return;
        };
        let Some(route) = self.route.take() else {
            return;
        };
        projects.update(cx, |screen, cx| screen.select_project(project, window, cx));
        // `project-picker[:route]` opens the crumb's picker over that place.
        match route.strip_prefix("project-picker") {
            Some(rest) => {
                self.go_route(rest.trim_start_matches(':'), window, cx);
                // After the selection's ProjectChanged, which closes popovers.
                cx.defer_in(window, |this, window, cx| {
                    this.toggle_project_picker(window, cx)
                });
            }
            None => self.go_route(&route, window, cx),
        }
        if self.demo && route == "context:knowledge-review-results" {
            if let Some(screen) = &self.context {
                screen.update(cx, |screen, cx| {
                    screen.preload_review(
                        crate::screens::knowledge_review::demo_report("demo-xemnas"),
                        cx,
                    )
                });
            }
        }
    }

    /// Opens `destination[:view]` in the selected project (the demo routes
    /// and the assistant's places share this).
    fn go_route(&mut self, route: &str, window: &mut Window, cx: &mut Context<Self>) {
        // `assistant[:route]` opens the assistant's panel over that place.
        let route = match route.strip_prefix("assistant") {
            Some(rest) => {
                self.assistant.update(cx, |assistant, cx| {
                    if !assistant.is_open() {
                        assistant.toggle(cx);
                    }
                });
                rest.trim_start_matches(':')
            }
            None => route,
        };
        // `theme-menu[:route]` opens the quick theme menu over that place.
        let route = match route.strip_prefix("theme-menu") {
            Some(rest) => {
                self.theme_menu.open(());
                rest.trim_start_matches(':')
            }
            None => route,
        };
        // `settings[:section]` opens the settings page; `settings:claude-code`
        // opens IA e privacidade with the Claude Code provider selected.
        if let Some(rest) = route.strip_prefix("settings") {
            let rest = rest.trim_start_matches(':');
            if rest == "claude-code" {
                if let Some(screen) = &self.settings {
                    screen.update(cx, |screen, _| {
                        screen.show_kind(application::profile::ProfileKind::ClaudeCode)
                    });
                }
            }
            let section = match rest {
                "appearance" => SettingsSection::Appearance,
                "language" => SettingsSection::Language,
                "opencode" => SettingsSection::OpenCode,
                "diagnostics" => SettingsSection::Diagnostics,
                _ => SettingsSection::Ai,
            };
            self.open_settings_at(section, cx);
            return;
        }
        if route == "review:queue" {
            self.switch_to(Destination::Review, window, cx);
            if let Some(inbox) = &self.inbox {
                inbox.update(cx, |screen, _| screen.open_queue());
            }
            return;
        }
        if matches!(route, "map:suggestions" | "review:ties") {
            self.review_tab = ReviewTab::Ties;
            self.switch_to(Destination::Review, window, cx);
            return;
        }
        let (destination, view) = route.split_once(':').unwrap_or((route, ""));
        let destination = match destination {
            "overview" => Destination::Overview,
            "decisions" => Destination::Decisions,
            "context" => Destination::Context,
            "map" => Destination::Map,
            _ => Destination::Review,
        };
        if !view.is_empty() {
            let view = view.to_owned();
            match destination {
                Destination::Map => {
                    if let Some(map) = &self.map {
                        map.update(cx, |screen, _| screen.open_route(view));
                    }
                }
                Destination::Decisions => {
                    if let Some(screen) = &self.decisions {
                        screen.update(cx, |screen, cx| screen.open_route(view, cx));
                    }
                }
                Destination::Context => {
                    if let Some(screen) = &self.context {
                        let view = view.clone();
                        screen.update(cx, |screen, cx| {
                            if view != "knowledge-review" {
                                screen.leave_review(cx);
                            }
                            if view == "end" {
                                screen.scroll_to_end();
                            } else {
                                screen.open_section(&view);
                            }
                        });
                    }
                }
                _ => {}
            }
        }
        self.switch_to(destination, window, cx);
    }

    /// Suggested ties waiting for a person, from the map.
    fn pending_ties(&self, cx: &Context<Self>) -> usize {
        self.map
            .as_ref()
            .map_or(0, |screen| screen.read(cx).pending_suggestions())
    }

    /// Opens the Revisão on the suggested ties.
    fn show_ties(&mut self, cx: &mut Context<Self>) {
        self.retire_context_surface(cx);
        self.destination = Destination::Review;
        self.set_review_tab(ReviewTab::Ties, cx);
    }

    fn set_review_tab(&mut self, tab: ReviewTab, cx: &mut Context<Self>) {
        self.review_tab = tab;
        if let Some(screen) = &self.map {
            screen.update(cx, |screen, cx| {
                screen.set_embedded(tab == ReviewTab::Ties, cx);
                if tab == ReviewTab::Ties {
                    screen.refresh(cx);
                }
            });
        }
        cx.notify();
    }

    /// The Revisão: the candidates, plus the map's suggested ties when there
    /// are any. One place and one count for everything that waits for a
    /// person; the switch only appears when there is a second list.
    fn render_review(&mut self, theme: &Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let colors = theme.colors;
        let ties = self.pending_ties(cx);
        let candidates = self
            .inbox
            .as_ref()
            .and_then(|screen| screen.read(cx).total_count());
        let body = if self.review_tab == ReviewTab::Ties {
            self.map.as_ref().map(|screen| {
                screen
                    .clone()
                    .cached(gpui::StyleRefinement::default().size_full())
                    .into_any_element()
            })
        } else {
            self.inbox.as_ref().map(|screen| {
                screen
                    .clone()
                    .cached(gpui::StyleRefinement::default().size_full())
                    .into_any_element()
            })
        }
        .unwrap_or_else(|| div().into_any_element());
        if ties == 0 && self.review_tab == ReviewTab::Candidates {
            return body;
        }
        let mut switch = crate::ui::patterns::segmented(theme).id("review-switch");
        for (tab, id, label) in [
            (
                ReviewTab::Candidates,
                "review-tab-candidates",
                t::tab_proposed_decisions(),
            ),
            (ReviewTab::Ties, "review-tab-ties", t::tab_suggested_links()),
        ] {
            switch = switch.child(
                crate::ui::patterns::segment_label(theme, id, label, self.review_tab == tab)
                    .on_click(cx.listener(move |this, _, _, cx| this.set_review_tab(tab, cx))),
            );
        }
        let waiting = format!(
            "{} · {}",
            candidates.map_or_else(|| "…".to_owned(), t::decisions_count),
            t::links_count(ties)
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S4))
                    .px(px(SpacingScale::S4))
                    .py(px(SpacingScale::S2))
                    .border_b_1()
                    .border_color(colors.hairline_divider())
                    .child(switch)
                    .child(
                        text_style(div(), TypeScale::META)
                            .text_color(colors.text_muted())
                            .child(t::waiting_for_you(&waiting)),
                    ),
            )
            .child(div().flex_1().min_h(px(0.0)).child(body))
            .into_any_element()
    }

    fn copy_startup_details(&mut self, cx: &mut Context<Self>) {
        let Some(error) = &self.startup_error else {
            return;
        };
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(error.technical_line()));
        let message = t::startup_error_copied().to_owned();
        self.startup_notice = Some(message.clone());
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(TOAST_DURATION).await;
            let _ = this.update(cx, |this, cx| {
                if this.startup_notice.as_deref() == Some(message.as_str()) {
                    this.startup_notice = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// The failure screen, as a card over the wallpaper like the content
    /// of the app, with the real ways out.
    fn render_startup_error(
        &self,
        theme: &Theme,
        error: &StartupError,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let card = startup_error::view(
            theme,
            error,
            |_, _, cx| {
                let dir = application::AppPaths::from_env().data_dir;
                // The folder may not exist yet when the failure is "cannot open".
                let _ = std::fs::create_dir_all(&dir);
                cx.open_with_system(&dir);
            },
            cx.listener(|this, _, _, cx| this.copy_startup_details(cx)),
        );
        div()
            .size_full()
            .p(px(SpacingScale::S2))
            .child(
                div()
                    .id("startup-error")
                    .relative()
                    .size_full()
                    .rounded(theme.radius.surface())
                    .border_1()
                    .border_color(theme.colors.hairline_divider())
                    .bg(theme.colors.content())
                    .role(Role::Alert)
                    .aria_label(t::startup_error_eyebrow())
                    .child(card)
                    .children(
                        self.startup_notice
                            .as_deref()
                            .map(|notice| toast(theme, notice, 24.0)),
                    ),
            )
            .into_any_element()
    }

    /// Identifies opt-in sample data visibly, without changing navigation.
    pub fn set_demo(&mut self, demo: bool) {
        self.demo = demo;
    }

    /// Focuses the actual next action rather than an inert path field.
    /// With a project that is its crumb (the picker); without one, the
    /// empty state's Abrir pasta.
    pub fn initial_focus(&self, cx: &App) -> FocusHandle {
        let Some(projects) = &self.projects else {
            return self.focus.clone();
        };
        let projects = projects.read(cx);
        if projects.selected_project().is_some() {
            self.project_focus.clone()
        } else {
            projects.initial_focus()
        }
    }

    fn on_tab_next(&mut self, _: &TabNext, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_next(cx);
    }

    fn on_tab_prev(&mut self, _: &TabPrev, window: &mut Window, cx: &mut Context<Self>) {
        window.focus_prev(cx);
    }

    fn on_focus_search(&mut self, _: &FocusSearch, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings_open {
            return;
        }
        if self
            .projects
            .as_ref()
            .and_then(|screen| screen.read(cx).selected_project())
            .is_none()
        {
            window.focus(&self.initial_focus(cx), cx);
            return;
        }
        match search_target(self.destination) {
            Destination::Decisions => {
                if let Some(screen) = &self.decisions {
                    screen.update(cx, |screen, cx| screen.focus_search(window, cx));
                }
            }
            Destination::Map => {
                if let Some(screen) = &self.map {
                    screen.update(cx, |screen, cx| screen.focus_search(window, cx));
                }
            }
            _ => {
                if self.destination != Destination::Review {
                    self.switch_to(Destination::Review, window, cx);
                }
                window.focus(&self.search.read(cx).focus_handle(cx), cx);
            }
        }
    }

    fn toggle_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.is_open() {
            self.close_palette(window, cx);
            return;
        }
        self.dismiss_project_panel(cx);
        let field = cx.new(|cx| {
            let mut field = SearchField::new(cx);
            field.stretch();
            field.set_context(t::palette_placeholder(), cx);
            field
        });
        let subscription = cx.subscribe(&field, |shell, _, _: &SearchChanged, cx| {
            if let Some(palette) = shell.palette.open_mut() {
                palette.highlighted = 0;
            }
            cx.notify();
        });
        window.focus(&field.read(cx).focus_handle(cx), cx);
        self.palette.open(Palette {
            field,
            highlighted: 0,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Starts the palette's exit; it stays drawn, without input, while it
    /// fades toward the top.
    fn close_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.palette.begin_close() {
            reap(cx, |shell: &mut Self| &mut shell.palette);
        }
        window.focus(&self.focus, cx);
        cx.notify();
    }

    /// Starts the project popover's exit (no focus change).
    fn dismiss_project_panel(&mut self, cx: &mut Context<Self>) {
        if self.project_panel.begin_close() {
            reap(cx, |shell: &mut Self| &mut shell.project_panel);
            if let Some(projects) = &self.projects {
                projects.update(cx, |projects, _| projects.picker_dismissed());
            }
        }
    }

    /// Everything the palette can reach right now, from data already loaded.
    fn palette_items(&self, cx: &App) -> Vec<PaletteItem<Command>> {
        let mut items = Vec::new();
        let selected = self
            .projects
            .as_ref()
            .and_then(|screen| screen.read(cx).selected_project());
        if selected.is_some() {
            if self
                .context
                .as_ref()
                .is_some_and(|screen| screen.read(cx).has_reviewer(cx))
            {
                items.push(PaletteItem {
                    group: t::group_go_to(),
                    label: t::review_knowledge().into(),
                    detail: Some(t::review_knowledge_detail().into()),
                    glyph: IconName::Layers,
                    shortcut: None,
                    command: Command::KnowledgeReview,
                });
            }
            for destination in [
                Destination::Overview,
                Destination::Review,
                Destination::Decisions,
                Destination::Context,
                Destination::Map,
            ] {
                items.push(PaletteItem {
                    group: t::group_go_to(),
                    label: destination.label().to_owned(),
                    detail: None,
                    glyph: destination.glyph(),
                    shortcut: Some(destination.shortcut()),
                    command: Command::Go(destination),
                });
            }
        }
        if let Some(inbox) = &self.inbox {
            for (id, question) in inbox.read(cx).palette_rows() {
                items.push(PaletteItem {
                    group: t::group_candidates(),
                    label: question,
                    detail: None,
                    glyph: IconName::Inbox,
                    shortcut: None,
                    command: Command::Candidate(id),
                });
            }
        }
        if let (true, Some(decisions)) = (selected.is_some(), &self.decisions) {
            let parts = decisions.read(cx).palette_parts();
            if !parts.is_empty() {
                items.push(PaletteItem {
                    group: t::group_go_to(),
                    label: t::decisions_by_part().into(),
                    detail: Some(t::decisions_by_part_detail().into()),
                    glyph: IconName::Component,
                    shortcut: None,
                    command: Command::DecisionsByPart(None),
                });
            }
            for (id, name, count) in parts {
                items.push(PaletteItem {
                    group: t::decisions_by_part(),
                    label: t::decisions_about(&name),
                    detail: Some(t::in_effect_count(count)),
                    glyph: IconName::Component,
                    shortcut: None,
                    command: Command::DecisionsByPart(Some(id)),
                });
            }
        }
        if let Some(decisions) = &self.decisions {
            for (id, question) in decisions.read(cx).palette_rows() {
                items.push(PaletteItem {
                    group: t::nav_decisions(),
                    label: question,
                    detail: None,
                    glyph: IconName::Decision,
                    shortcut: None,
                    command: Command::Decision(id),
                });
            }
        }
        if let (true, Some(map)) = (selected.is_some(), &self.map) {
            items.extend(map_palette_items(map.read(cx).palette_entities()));
        }
        if let Some(projects) = &self.projects {
            for (id, name, location) in projects.read(cx).palette_projects() {
                items.push(PaletteItem {
                    group: t::group_projects(),
                    label: name,
                    detail: Some(location),
                    glyph: IconName::Folder,
                    shortcut: None,
                    command: Command::Project(id),
                });
            }
        }
        if selected.is_some() {
            items.push(PaletteItem {
                group: t::group_actions(),
                label: t::project_properties().into(),
                detail: None,
                glyph: IconName::Info,
                shortcut: None,
                command: Command::ProjectPanel,
            });
        }
        items.push(PaletteItem {
            group: t::group_actions(),
            label: t::open_folder().into(),
            detail: Some(t::open_folder_detail().into()),
            glyph: IconName::FolderPlus,
            shortcut: None,
            command: Command::OpenFolder,
        });
        let mode = cx.try_global::<ThemeMode>().copied().unwrap_or_default();
        items.push(PaletteItem {
            group: t::group_actions(),
            label: t::use_theme(mode.toggled().label()),
            detail: None,
            glyph: IconName::Contrast,
            shortcut: None,
            command: Command::ToggleTheme,
        });
        items.push(PaletteItem {
            group: t::group_actions(),
            label: if self.focus_mode {
                t::show_status_bar().to_owned()
            } else {
                t::focus_mode().to_owned()
            },
            detail: None,
            glyph: IconName::Expand,
            shortcut: Some("Ctrl \\"),
            command: Command::FocusMode,
        });
        items.push(PaletteItem {
            group: t::group_actions(),
            label: t::talk_to_assistant().to_owned(),
            detail: None,
            glyph: IconName::Hood,
            shortcut: None,
            command: Command::Assistant,
        });
        if self.settings.is_some() {
            items.push(PaletteItem {
                group: t::group_actions(),
                label: t::settings().into(),
                detail: None,
                glyph: IconName::Settings,
                shortcut: None,
                command: Command::OpenSettings,
            });
            for (section, label, detail, glyph) in [
                (
                    SettingsSection::OpenCode,
                    t::test_opencode(),
                    settings_at("OpenCode"),
                    IconName::Link,
                ),
                (
                    SettingsSection::Diagnostics,
                    t::diagnostics_tasks(),
                    settings_at(t::section_diagnostics()),
                    IconName::Activity,
                ),
                (
                    SettingsSection::Ai,
                    t::ai_privacy(),
                    settings_at(t::section_ai()),
                    IconName::Shield,
                ),
                (
                    SettingsSection::Appearance,
                    t::theme_and_background(),
                    settings_at(t::section_appearance()),
                    IconName::Contrast,
                ),
            ] {
                items.push(PaletteItem {
                    group: t::settings(),
                    label: label.into(),
                    detail: Some(detail),
                    glyph,
                    shortcut: None,
                    command: Command::SettingsAt(section),
                });
            }
            items.push(PaletteItem {
                group: t::settings(),
                label: crate::i18n::settings::language_palette().into(),
                detail: Some(crate::i18n::settings::settings_at(
                    crate::i18n::settings::language_title(),
                )),
                glyph: IconName::Globe,
                shortcut: None,
                command: Command::SettingsAt(SettingsSection::Language),
            });
        }
        items
    }

    fn visible_palette_items(&self, cx: &App) -> Vec<PaletteItem<Command>> {
        let query = self
            .palette
            .get()
            .map(|palette| palette.field.read(cx).value().to_owned())
            .unwrap_or_default();
        palette::filter(&self.palette_items(cx), &query)
    }

    fn move_palette(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.visible_palette_items(cx).len();
        if let Some(palette) = self.palette.open_mut() {
            palette.highlighted = wrap_step(palette.highlighted, delta, count);
            cx.notify();
        }
    }

    fn run_palette(&mut self, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let items = self.visible_palette_items(cx);
        let Some(highlighted) = self.palette.as_open().map(|palette| palette.highlighted) else {
            return;
        };
        let Some(item) = items.get(index.unwrap_or(highlighted)).cloned() else {
            return;
        };
        self.close_palette(window, cx);
        match item.command {
            Command::KnowledgeReview => self.go_route("context:knowledge-review", window, cx),
            Command::DecisionsByPart(part) => {
                self.switch_to(Destination::Decisions, window, cx);
                if let Some(screen) = &self.decisions {
                    screen.update(cx, |screen, cx| match part {
                        Some(part) => screen.choose_part(Some(part), cx),
                        None => screen.open_part_menu(cx),
                    });
                }
            }
            Command::Go(destination) => self.switch_to(destination, window, cx),
            Command::Project(id) => {
                if let Some(projects) = &self.projects {
                    projects.update(cx, |screen, cx| screen.select_project(id, window, cx));
                }
            }
            Command::Candidate(id) => {
                self.switch_to(Destination::Review, window, cx);
                if let Some(inbox) = &self.inbox {
                    inbox.update(cx, |screen, cx| screen.open_candidate(id, window, cx));
                }
            }
            Command::Decision(id) => {
                self.switch_to(Destination::Decisions, window, cx);
                if let Some(decisions) = &self.decisions {
                    decisions.update(cx, |screen, cx| screen.open_decision(id, cx));
                }
            }
            Command::MapPage(page) => {
                self.switch_to(Destination::Map, window, cx);
                if let Some(map) = &self.map {
                    map.update(cx, |screen, cx| screen.show_page(page, cx));
                }
            }
            Command::MapEntity(id) => {
                self.switch_to(Destination::Map, window, cx);
                if let Some(map) = &self.map {
                    map.update(cx, |screen, cx| screen.show_entity(id, cx));
                }
            }
            Command::ProjectPanel => self.open_project_properties(window, cx),
            Command::OpenFolder => {
                if let Some(projects) = &self.projects {
                    projects.update(cx, |screen, cx| screen.open_folder_dialog(cx));
                }
            }
            Command::ToggleTheme => self.toggle_theme(window, cx),
            Command::FocusMode => self.toggle_focus_mode(cx),
            Command::Assistant => self.assistant.update(cx, |assistant, cx| {
                if !assistant.is_open() {
                    assistant.toggle(cx);
                }
            }),
            Command::OpenSettings => self.toggle_settings(window, cx),
            Command::SettingsAt(section) => self.open_settings_at(section, cx),
        }
        cx.notify();
    }

    /// The palette overlay: a dimmed window and a centred list under a field.
    fn render_palette(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let theme = self.theme;
        let field = self.palette.get()?.field.clone();
        let highlighted = self.palette.get()?.highlighted;
        let exit = self.palette.exit_progress();
        let items = self.visible_palette_items(cx);
        let mut list = div()
            .id("palette-list")
            .max_h(px(PALETTE_MAX_HEIGHT))
            .overflow_y_scroll()
            .py(px(SpacingScale::S1));
        let mut group = "";
        for (index, item) in items.iter().enumerate() {
            if item.group != group {
                group = item.group;
                list = list.child(
                    section_label(&theme, group)
                        .px(px(SpacingScale::S4))
                        .pt(px(SpacingScale::S3))
                        .pb(px(SpacingScale::S1)),
                );
            }
            let active = index == highlighted;
            let foreground = if active {
                theme.colors.text_primary()
            } else {
                theme.colors.text_secondary()
            };
            list = list.child(
                text_style(div(), TypeScale::BODY_SMALL)
                    .id(("palette-item", index))
                    .mx(px(SpacingScale::S2))
                    .h(px(ControlSize::MD + 4.0))
                    .px(px(SpacingScale::S2))
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S2))
                    .rounded(theme.radius.control())
                    // On the floating surface `selection` is nearly the panel colour;
                    // a lavender veil reads as the highlight on both materials.
                    .when(active, |row| row.bg(theme.colors.glass_fill_medium()))
                    .text_color(foreground)
                    .cursor_pointer()
                    .on_mouse_move(cx.listener(move |this, _, _, cx| {
                        if let Some(palette) = this.palette.open_mut() {
                            if palette.highlighted != index {
                                palette.highlighted = index;
                                cx.notify();
                            }
                        }
                    }))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.run_palette(Some(index), window, cx)
                    }))
                    .child(icon(item.glyph, 14.0, foreground))
                    .child(div().min_w(px(0.0)).truncate().child(item.label.clone()))
                    .children(item.detail.clone().map(|detail| {
                        text_style(div(), TypeScale::META)
                            .min_w(px(0.0))
                            .flex_1()
                            .truncate()
                            .text_color(theme.colors.text_muted())
                            .child(detail)
                    }))
                    .when(item.detail.is_none(), |row| row.child(div().flex_1()))
                    .children(item.shortcut.map(|key| kbd(theme.colors.text_muted(), key))),
            );
        }
        if items.is_empty() {
            list = list.child(
                text_style(div(), TypeScale::BODY_SMALL)
                    .px(px(SpacingScale::S4))
                    .py(px(SpacingScale::S4))
                    .text_color(theme.colors.text_muted())
                    .child(t::palette_empty()),
            );
        }
        let panel = div()
            .id("palette")
            .key_context("Palette")
            .w(px(560.0))
            .max_w(gpui::relative(0.9))
            .mt(gpui::relative(0.12))
            .flex()
            .flex_col()
            .rounded(theme.radius.dialog())
            .border_1()
            .border_color(theme.colors.hairline_divider())
            .bg(theme.colors.floating())
            .shadow(crate::ui::material::elevation(
                &theme,
                crate::ui::material::Elevation::Dialog,
            ))
            .occlude()
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_action(cx.listener(|this, _: &PaletteDown, _, cx| this.move_palette(1, cx)))
            .on_action(cx.listener(|this, _: &PaletteUp, _, cx| this.move_palette(-1, cx)))
            .on_action(
                cx.listener(|this, _: &PaletteRun, window, cx| this.run_palette(None, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &PaletteClose, window, cx| this.toggle_palette(window, cx)),
            )
            .child(
                div()
                    .p(px(SpacingScale::S2))
                    .border_b_1()
                    .border_color(theme.colors.hairline_divider())
                    .child(field),
            )
            .child(list)
            .child(
                text_style(div(), TypeScale::META)
                    .px(px(SpacingScale::S4))
                    .py(px(SpacingScale::S2))
                    .flex()
                    .gap(px(SpacingScale::S3))
                    .border_t_1()
                    .border_color(theme.colors.hairline_divider())
                    .text_color(theme.colors.text_muted())
                    .children(
                        [
                            ("↑↓", t::hint_navigate()),
                            ("↵", t::hint_open()),
                            ("esc", t::close()),
                        ]
                        .into_iter()
                        .map(|(key, label)| {
                            div()
                                .flex()
                                .items_center()
                                .gap(px(SpacingScale::S2))
                                .child(kbd(theme.colors.text_muted(), key))
                                .child(label)
                        }),
                    ),
            );
        Some(
            deferred(
                div()
                    .id("palette-scrim")
                    .absolute()
                    .inset_0()
                    .flex()
                    .justify_center()
                    .items_start()
                    .bg(theme.colors.scrim())
                    .occlude()
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            if this.palette.is_open() {
                                this.close_palette(window, cx);
                            }
                        }),
                    )
                    .opacity(1.0 - exit.unwrap_or(0.0))
                    .child(match exit {
                        // Arrives from just above, leaves back toward the top.
                        None => menu_in("palette-in", -6.0, div().child(panel)).into_any_element(),
                        Some(t) => {
                            menu_out("palette-out", -6.0, t, div().child(panel)).into_any_element()
                        }
                    }),
            )
            .with_priority(3)
            .into_any_element(),
        )
    }

    fn on_move(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        match self.destination {
            Destination::Review => {
                if let Some(screen) = &self.inbox {
                    screen.update(cx, |screen, cx| screen.move_selection(delta, window, cx));
                }
            }
            Destination::Decisions => {
                if let Some(screen) = &self.decisions {
                    screen.update(cx, |screen, cx| screen.move_selection(delta, window, cx));
                }
            }
            Destination::Context | Destination::Map | Destination::Overview => {}
        }
    }

    fn on_review_key(&mut self, action: usize, window: &mut Window, cx: &mut Context<Self>) {
        if self.destination != Destination::Review {
            return;
        }
        if let Some(screen) = &self.inbox {
            screen.update(cx, |screen, cx| screen.run_shortcut(action, window, cx));
        }
    }

    /// Changes what Revisão shows from a key; the key goes on when it has
    /// nothing to do there.
    fn on_review_view(&mut self, view: ReviewView, window: &mut Window, cx: &mut Context<Self>) {
        let handled = self.destination == Destination::Review
            && self.inbox.as_ref().is_some_and(|screen| {
                screen.update(cx, |screen, cx| screen.run_view(view, window, cx))
            });
        if !handled {
            cx.propagate();
        }
    }

    /// Opens Decisões from the empty queue.
    fn show_decisions(&mut self, cx: &mut Context<Self>) {
        self.retire_context_surface(cx);
        self.destination = Destination::Decisions;
        if let Some(decisions) = &self.decisions {
            decisions.update(cx, |screen, cx| screen.refresh(cx));
        }
        cx.notify();
    }

    /// Cancels review work before replacing the visible Contexto surface.
    fn retire_context_surface(&mut self, cx: &mut Context<Self>) {
        if context_surface_visible(self.destination, self.settings_open) {
            if let Some(screen) = &self.context {
                screen.update(cx, |screen, cx| screen.leave_review(cx));
            }
        }
    }

    /// Opens a decision in Decisões from another destination (Contexto).
    fn show_decision(&mut self, id: String, cx: &mut Context<Self>) {
        self.retire_context_surface(cx);
        self.destination = Destination::Decisions;
        if let Some(decisions) = &self.decisions {
            decisions.update(cx, |screen, cx| screen.open_decision(id, cx));
        }
        cx.notify();
    }

    fn switch_to(&mut self, destination: Destination, window: &mut Window, cx: &mut Context<Self>) {
        if destination != Destination::Context {
            self.retire_context_surface(cx);
        }
        self.destination = destination;
        window.focus(&self.destination_focus[destination.index()], cx);
        match destination {
            Destination::Review => {
                self.search.update(cx, |search, cx| {
                    search.set_context(t::filter_candidates(), cx)
                });
                if let Some(screen) = &self.inbox {
                    screen.update(cx, |screen, cx| {
                        screen.refresh(cx);
                        screen.focus_surface(window, cx);
                    });
                }
                let ties = self.review_tab == ReviewTab::Ties;
                if let Some(screen) = &self.map {
                    screen.update(cx, |screen, cx| {
                        screen.set_embedded(ties, cx);
                        screen.refresh(cx);
                    });
                }
            }
            Destination::Decisions => {
                if let Some(screen) = &self.decisions {
                    screen.update(cx, |screen, cx| screen.refresh(cx));
                }
            }
            Destination::Context => {
                if let Some(screen) = &self.context {
                    screen.update(cx, |screen, cx| screen.refresh(cx));
                }
            }
            Destination::Map => {
                if let Some(screen) = &self.map {
                    screen.update(cx, |screen, cx| {
                        screen.set_embedded(false, cx);
                        screen.refresh(cx);
                    });
                }
            }
            Destination::Overview => {
                if let Some(screen) = &self.overview {
                    screen.update(cx, |screen, cx| screen.refresh(cx));
                }
            }
        }
        cx.notify();
    }

    /// The crumb and `Ctrl P`: opens or closes the project picker.
    fn toggle_project_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // The press that dismissed the popover (outside click on the crumb)
        // must not reopen it on the same click.
        if self.project_panel.take_press_was_open() || self.project_panel.is_open() {
            self.close_project_panel(window, cx);
            return;
        }
        let Some(projects) = self.projects.clone() else {
            return;
        };
        if self.palette.is_open() {
            self.close_palette(window, cx);
        }
        self.project_panel.open(ProjectPopover::Picker);
        let crumb = self.project_focus.clone();
        projects.update(cx, |projects, cx| projects.open_picker(crumb, window, cx));
        cx.notify();
    }

    /// The palette's "Propriedades do projeto": the current project's panel.
    fn open_project_properties(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(projects) = self.projects.clone() else {
            return;
        };
        projects.update(cx, |projects, _| projects.show_current_properties());
        self.project_panel.open(ProjectPopover::Properties);
        window.focus(&projects.read(cx).panel_focus(), cx);
        cx.notify();
    }

    /// One key in the open picker; a pick or Esc closes it (focus goes back
    /// to the crumb from the picker itself).
    fn picker_key(&mut self, key: PickerKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(projects) = self.projects.clone() else {
            return;
        };
        if projects.update(cx, |projects, cx| projects.picker_key(key, window, cx)) {
            self.dismiss_project_panel(cx);
        }
        cx.notify();
    }

    fn close_project_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.project_panel.is_open() {
            self.dismiss_project_panel(cx);
            window.focus(&self.project_focus, cx);
        }
        cx.notify();
    }

    /// The project name as a quiet button: it opens the project picker.
    fn project_crumb(&self, name: String, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let open = self.project_panel.is_open();
        text_style(div(), TypeScale::ROW_TITLE)
            .id("project-crumb")
            .h(px(ControlSize::SM))
            .px(px(SpacingScale::S2))
            .flex()
            .items_center()
            .gap(px(6.0))
            .max_w(px(280.0))
            .rounded(theme.radius.control())
            .when(open, |crumb| crumb.bg(theme.colors.selection()))
            .when(!open, |crumb| {
                crumb.hover(move |style| style.bg(theme.colors.hover_veil()))
            })
            .role(Role::Button)
            .aria_label(t::switch_project_aria(&name))
            .aria_expanded(open)
            .tooltip(tooltip(t::switch_project(), Some("Ctrl P")))
            .track_focus(&self.project_focus)
            .focus_visible(focus_ring(&theme))
            .cursor_pointer()
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, _| this.project_panel.note_trigger_press()),
            )
            .on_click(cx.listener(|this, _, window, cx| this.toggle_project_picker(window, cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_project_picker(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(div().min_w(px(0.0)).truncate().child(name))
            .child(icon(IconName::ChevronDown, 12.0, theme.colors.text_muted()))
    }

    /// One tab recipe for every project destination: quiet at rest, a soft
    /// filled pill when selected, no underline or outline competing with it.
    fn nav_tab(&self, destination: Destination, cx: &mut Context<Self>) -> impl IntoElement {
        let hovered = self.hovered_tab == Some(destination);
        let theme = self.theme;
        let selected = self.destination == destination;
        let foreground = if selected {
            theme.colors.text_primary()
        } else {
            theme.colors.text_muted()
        };
        let glyph = icon(destination.glyph(), 14.0, foreground);
        let count = (destination == Destination::Review).then(|| {
            self.inbox
                .as_ref()
                .and_then(|screen| screen.read(cx).total_count())
                .map(|count| (count + self.pending_ties(cx)).to_string())
                .unwrap_or_else(|| "…".into())
        });
        text_style(div(), TypeScale::BODY_SMALL)
            .id(destination.id())
            .h(px(ControlSize::SM))
            .px(px(10.0))
            .flex()
            .items_center()
            .gap(px(SpacingScale::S2))
            .rounded(theme.radius.control())
            .role(Role::Tab)
            .aria_label(destination.label())
            .aria_selected(selected)
            .track_focus(&self.destination_focus[destination.index()])
            .focus_visible(focus_ring(&theme))
            .cursor_pointer()
            .when(selected, |tab| tab.text_color(theme.colors.text_primary()))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if track_hover(&mut this.hovered_tab, destination, *hovered) {
                    cx.notify();
                }
            }))
            .on_click(
                cx.listener(move |this, _, window, cx| this.switch_to(destination, window, cx)),
            )
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.switch_to(destination, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(glyph)
            .child(destination.label())
            .children(count.map(|count| count_chip(&theme, count)))
            .tooltip(tooltip(destination.label(), Some(destination.shortcut())))
            .with_spring(
                ElementId::Name(format!("{}-hover", destination.id()).into()),
                SpringAnimation::new(MotionTokens::HOVER_SPRING).to(hovered && !selected),
                move |tab, phase| {
                    if selected {
                        return tab;
                    }
                    let veil = theme.colors.hover_veil();
                    tab.bg(phase.interpolate_between_clamped(0.0..=1.0, veil.alpha(0.0), veil))
                        .text_color(phase.interpolate_between_clamped(
                            0.0..=1.0,
                            theme.colors.text_muted(),
                            theme.colors.text_secondary(),
                        ))
                },
            )
    }

    fn toggle_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let next = cx
            .try_global::<ThemeMode>()
            .copied()
            .unwrap_or_default()
            .toggled();
        crate::ui::appearance::update(cx, |appearance| appearance.theme = next);
        window.refresh();
        cx.notify();
    }

    /// A quiet icon action in the title bar; the palette name lives in the
    /// accessible label instead of a permanent text chip beside the brand.
    fn theme_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let mode = cx.try_global::<ThemeMode>().copied().unwrap_or_default();
        icon_action(&theme, "theme-switch", &t::theme_aria(mode.label()))
            .tooltip(tooltip(t::theme_tooltip(mode.label()), None))
            .mr(px(SpacingScale::S2))
            .track_focus(&self.theme_focus)
            .aria_expanded(self.theme_menu.is_open())
            .when(self.theme_menu.is_open(), |button| {
                button.bg(theme.colors.glass_fill_medium())
            })
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|this, _, _, _| this.theme_menu.note_trigger_press()),
            )
            .on_click(cx.listener(Self::on_theme_click))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.toggle_theme_menu(window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(icon(
                IconName::Contrast,
                16.0,
                theme.colors.text_secondary(),
            ))
    }

    /// The opening mark: the mascot and the wordmark over the theme's
    /// canvas for a beat, then a fade that lifts away. Gone after
    /// [`OPENING`]; skipped under reduced motion.
    fn opening_mark(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if cx.reduce_motion() || self.opened_at.elapsed() >= OPENING {
            return None;
        }
        let theme = self.theme;
        let spec = crate::ui::motion::spec::OPENING_OUT;
        let hold = OPENING.saturating_sub(spec.duration());
        let total = OPENING.as_millis() as f32;
        let hold_ms = hold.as_millis() as f32;
        // Keep painting until the mark is gone, then one last frame drops it.
        if !self.opening_scheduled {
            self.opening_scheduled = true;
            let done = self.opened_at + OPENING;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(done.saturating_duration_since(std::time::Instant::now()))
                    .await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
            .detach();
        }
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .bg(theme.colors.canvas())
                .occlude()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(SpacingScale::S3))
                        .child(gpui::img(crate::screens::assistant::portrait()).size(px(112.0)))
                        .child(wordmark(&theme, 22.0, 600.0)),
                )
                .with_animation(
                    "opening-mark",
                    gpui::Animation::new(OPENING),
                    move |mark, t| {
                        let elapsed = t * total;
                        let out = if elapsed <= hold_ms {
                            0.0
                        } else {
                            spec.progress((elapsed - hold_ms) / (total - hold_ms))
                        };
                        mark.opacity(1.0 - out).top(px(-8.0 * out))
                    },
                )
                .into_any_element(),
        )
    }

    fn toggle_focus_mode(&mut self, cx: &mut Context<Self>) {
        self.focus_mode = !self.focus_mode;
        self.focus_toggles = self.focus_toggles.wrapping_add(1);
        // Without the bar its mascot is gone, so the empty queue's lake
        // shows its own again.
        let status_bar = !self.focus_mode;
        if let Some(inbox) = &self.inbox {
            inbox.update(cx, |inbox, cx| inbox.set_status_bar(status_bar, cx));
        }
        cx.notify();
    }

    fn toggle_theme_menu(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.theme_menu.take_press_was_open() || self.theme_menu.is_open() {
            self.close_theme_menu(cx);
        } else {
            self.theme_menu.open(());
            cx.notify();
        }
    }

    fn close_theme_menu(&mut self, cx: &mut Context<Self>) {
        if self.theme_menu.begin_close() {
            reap(cx, |shell: &mut Self| &mut shell.theme_menu);
        }
        cx.notify();
    }

    /// The quick theme menu: the five themes with a swatch each, and the
    /// way to the background and the rest of the appearance.
    fn render_theme_menu(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        self.theme_menu.get()?;
        let exit = self.theme_menu.exit_progress();
        let theme = self.theme;
        let colors = theme.colors;
        let current = cx.try_global::<ThemeMode>().copied().unwrap_or_default();
        let mut list = div().flex().flex_col().p(px(SpacingScale::S1));
        for mode in ThemeMode::ALL {
            let swatch = mode.theme().colors;
            let selected = mode == current;
            list = list.child(
                div()
                    .id(("theme-menu-item", mode as usize))
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S3))
                    .h(px(ControlSize::MD))
                    .px(px(SpacingScale::S2))
                    .rounded(theme.radius.control())
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.glass_fill_medium()))
                    .role(Role::MenuItemRadio)
                    .aria_label(mode.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if !this.theme_menu.is_open() {
                            return;
                        }
                        crate::ui::appearance::update(cx, |appearance| appearance.theme = mode);
                        this.close_theme_menu(cx);
                        window.refresh();
                    }))
                    .child(
                        div()
                            .size(px(18.0))
                            .flex_none()
                            .rounded_full()
                            .border_1()
                            .border_color(colors.glass_border_card_hover())
                            .bg(swatch.canvas())
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(
                                div()
                                    .size(px(8.0))
                                    .rounded_full()
                                    .bg(swatch.accent_emphasis()),
                            ),
                    )
                    .child(
                        text_style(div(), TypeScale::BODY_SMALL)
                            .flex_1()
                            .text_color(if selected {
                                colors.text_primary()
                            } else {
                                colors.text_secondary()
                            })
                            .child(mode.label()),
                    )
                    .when(selected, |row| {
                        row.child(icon(IconName::Check, 14.0, colors.accent_hover()))
                    }),
            );
        }
        let more = div()
            .id("theme-menu-more")
            .flex()
            .items_center()
            .gap(px(SpacingScale::S3))
            .h(px(ControlSize::MD))
            .mx(px(SpacingScale::S1))
            .mb(px(SpacingScale::S1))
            .px(px(SpacingScale::S2))
            .rounded(theme.radius.control())
            .cursor_pointer()
            .hover(move |style| style.bg(colors.glass_fill_medium()))
            .role(Role::MenuItem)
            .aria_label(t::background_more_aria())
            .on_click(cx.listener(|this, _, _, cx| {
                if !this.theme_menu.is_open() {
                    return;
                }
                this.close_theme_menu(cx);
                this.open_settings_at(SettingsSection::Appearance, cx);
            }))
            .child(icon(IconName::Settings, 14.0, colors.text_muted()))
            .child(
                text_style(div(), TypeScale::BODY_SMALL)
                    .text_color(colors.text_secondary())
                    .child(t::background_more()),
            );
        let menu = div()
            .id("theme-menu")
            .w(px(240.0))
            .rounded(theme.radius.surface())
            .border_1()
            .border_color(colors.glass_border_card())
            .bg(colors.floating())
            .shadow(crate::ui::material::elevation(
                &theme,
                crate::ui::material::Elevation::Floating,
            ))
            .occlude()
            .role(Role::Menu)
            .aria_label(t::theme_menu())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| this.close_theme_menu(cx)))
            .child(list)
            .child(
                div()
                    .h(px(1.0))
                    .mx(px(SpacingScale::S2))
                    .my(px(SpacingScale::S1))
                    .bg(colors.hairline_divider()),
            )
            .child(more);
        let menu = match exit {
            None => menu_in("theme-menu-in", -4.0, menu).into_any_element(),
            Some(t) => menu_out("theme-menu-out", -4.0, t, menu).into_any_element(),
        };
        Some(
            deferred(
                div()
                    .absolute()
                    .top(px(TITLE_BAR_HEIGHT - 2.0))
                    .right(px(46.0 * 3.0 + SpacingScale::S2))
                    .child(menu),
            )
            .with_priority(2)
            .into_any_element(),
        )
    }

    /// Opens the app-level settings page, or returns to the projects.
    /// Opens the settings page on `section` (the status bar's line leads to
    /// the integration or to the failures behind its counts).
    fn open_settings_at(&mut self, section: SettingsSection, cx: &mut Context<Self>) {
        if self.settings.is_some() {
            self.retire_context_surface(cx);
        }
        let Some(screen) = &self.settings else {
            return;
        };
        self.settings_open = true;
        screen.update(cx, |screen, cx| screen.open_section(section, cx));
        cx.notify();
    }

    fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.settings.is_some() && !self.settings_open {
            self.retire_context_surface(cx);
        }
        let Some(screen) = &self.settings else {
            return;
        };
        self.settings_open = !self.settings_open;
        if self.settings_open {
            screen.update(cx, |screen, cx| screen.open(cx));
        } else {
            window.focus(&self.initial_focus(cx), cx);
        }
        cx.notify();
    }

    fn settings_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.theme;
        let open = self.settings_open;
        icon_action(
            &theme,
            "settings-open",
            if open {
                t::settings_close()
            } else {
                t::settings()
            },
        )
        .mr(px(SpacingScale::S1))
        .track_focus(&self.settings_focus)
        .aria_selected(open)
        .when(open, |button| button.bg(theme.colors.selection()))
        .on_click(cx.listener(|this, _, window, cx| this.toggle_settings(window, cx)))
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                this.toggle_settings(window, cx);
                cx.stop_propagation();
            }
        }))
        .child(icon(
            IconName::Settings,
            16.0,
            if open {
                theme.colors.text_primary()
            } else {
                theme.colors.text_secondary()
            },
        ))
    }

    fn on_theme_click(
        &mut self,
        _: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_theme_menu(window, cx);
    }
}

impl<
        R: ProjectRepository
            + InboxStore
            + ReviewExceptionStore
            + DecisionStore
            + ContextStores
            + RelationSuggestionStore
            + application::jobs::JobRepository,
    > Render for Shell<R>
{
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self._activation.is_none() {
            self._activation = Some(cx.observe_window_activation(window, |shell, window, cx| {
                crate::ui::motion::clock::set_window_active(window.is_window_active(), cx);
                // Leaving the window is the end of a visit: the next briefing
                // counts from here.
                if !window.is_window_active() {
                    if let Some(project) = shell
                        .projects
                        .as_ref()
                        .and_then(|projects| projects.read(cx).selected_project())
                    {
                        crate::ui::visits::mark(
                            cx,
                            project.id().as_str(),
                            &crate::ui::visits::now(),
                        );
                    }
                }
            }));
        }
        let _probe = crate::ui::perf::Probe::start("shell");
        if self.route.is_some() {
            self.follow_route(window, cx);
        }
        // The material follows the system appearance; in a light theme it
        // turns pale under a dark palette, so the chrome stays opaque there.
        let glass = self.backdrop
            && matches!(
                window.appearance(),
                gpui::WindowAppearance::Dark | gpui::WindowAppearance::VibrantDark
            );
        if cx.try_global::<Backdrop>().copied() != Some(Backdrop(glass)) {
            cx.set_global(Backdrop(glass));
        }
        self.theme = Theme::current(cx);
        let theme = self.theme;
        if std::mem::take(&mut self.focus_review) {
            if let Some(screen) = &self.inbox {
                screen.update(cx, |screen, cx| screen.focus_surface(window, cx));
            }
        }
        if let Some(route) = self.pending_go.take() {
            self.settings_open = false;
            self.go_route(&route, window, cx);
        }
        // The settings page names itself while open; otherwise the project leads
        // the title so Alt+Tab and the taskbar tell windows and projects apart.
        let project_name = self
            .projects
            .as_ref()
            .and_then(|screen| screen.read(cx).selected_project())
            .map(|project| project.name().to_owned());
        let window_title = if self.settings_open {
            t::window_title_settings().to_owned()
        } else {
            match project_name {
                Some(name) => t::window_title_project(&name, self.destination.label()),
                None => "xemnas".to_owned(),
            }
        };
        window.set_window_title(&window_title);

        let title = div()
            .id("title-bar")
            .h(px(TITLE_BAR_HEIGHT))
            .flex_none()
            .pl(px(SpacingScale::S4))
            .flex()
            .items_center()
            .when(!theme.colors.is_glass(), |bar| bar.bg(theme.colors.rail()))
            .when(!theme.colors.is_glass(), |bar| {
                bar.border_b_1()
                    .border_color(theme.colors.hairline_divider())
            })
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S2))
                    .window_control_area(WindowControlArea::Drag)
                    .child(app_icon(18.0))
                    .child(wordmark(&theme, 14.0, 600.0))
                    .when(self.demo, |brand| {
                        brand.child(
                            text_style(div(), TypeScale::META)
                                .ml(px(SpacingScale::S2))
                                .px(px(SpacingScale::S2))
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(theme.colors.hairline_divider())
                                .text_color(theme.colors.text_muted())
                                .child(t::demo_badge()),
                        )
                    }),
            )
            .when(self.settings.is_some(), |title| {
                title.child(self.settings_button(cx))
            })
            .child(self.theme_button(cx))
            .child(window_controls(&theme, window.is_maximized()));

        let selected = self
            .projects
            .as_ref()
            .and_then(|screen| screen.read(cx).selected_project());
        let settings = self.settings.clone().filter(|_| self.settings_open);
        let body: gpui::AnyElement = if let Some(settings) = settings {
            fade_in(
                div().size_full().child(settings),
                ElementId::Name("content-settings".into()),
            )
            .into_any_element()
        } else if let Some(projects) = self.projects.clone() {
            let status = self.status_line(cx);
            let briefing = Briefing {
                project: selected.as_ref().map(|project| project.name().to_owned()),
                pending: selected.as_ref().and_then(|_| {
                    self.inbox
                        .as_ref()
                        .and_then(|screen| screen.read(cx).total_count())
                }),
            };
            self.assistant
                .update(cx, |assistant, cx| assistant.set_briefing(briefing, cx));
            let status_bar = self.status_bar(status, &theme);
            let panel_exit = self.project_panel.exit_progress();
            let tab_frame = self.tab_indicator.frame(
                TAB_ORDER
                    .iter()
                    .position(|d| *d == self.destination)
                    .unwrap_or(0),
                cx.reduce_motion(),
            );
            if tab_frame.is_some_and(|frame| frame.moving) {
                window.request_animation_frame();
            }
            let measure_tabs = self.tab_indicator.measure(cx.entity_id());
            let mut panel = match self.project_panel.get() {
                Some(ProjectPopover::Picker) => {
                    let picker = projects.update(cx, |screen, cx| screen.render_picker(cx));
                    Some(
                        div()
                            .key_context("ProjectPicker")
                            .on_action(cx.listener(|this, _: &PickerDown, window, cx| {
                                this.picker_key(PickerKey::Down, window, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PickerUp, window, cx| {
                                this.picker_key(PickerKey::Up, window, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PickerRun, window, cx| {
                                this.picker_key(PickerKey::Enter, window, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PickerClose, window, cx| {
                                this.picker_key(PickerKey::Escape, window, cx)
                            }))
                            .child(picker)
                            .into_any_element(),
                    )
                }
                Some(ProjectPopover::Properties) => {
                    projects.update(cx, |screen, cx| screen.render_project_panel(cx))
                }
                None => None,
            };
            let content = if selected.is_some() && self.destination == Destination::Overview {
                self.overview
                    .as_ref()
                    .map(|screen| {
                        screen
                            .clone()
                            .cached(gpui::StyleRefinement::default().size_full())
                            .into_any_element()
                    })
                    .unwrap_or_else(|| div().into_any_element())
            } else if selected.is_some() && self.destination == Destination::Map {
                self.map
                    .as_ref()
                    .map(|screen| {
                        screen
                            .clone()
                            .cached(gpui::StyleRefinement::default().size_full())
                            .into_any_element()
                    })
                    .unwrap_or_else(|| div().into_any_element())
            } else if selected.is_some() && self.destination == Destination::Context {
                self.context
                    .as_ref()
                    .map(|screen| {
                        screen
                            .clone()
                            .cached(gpui::StyleRefinement::default().size_full())
                            .into_any_element()
                    })
                    .unwrap_or_else(|| div().into_any_element())
            } else if selected.is_some() && self.destination == Destination::Decisions {
                self.decisions
                    .as_ref()
                    .map(|screen| {
                        screen
                            .clone()
                            .cached(gpui::StyleRefinement::default().size_full())
                            .into_any_element()
                    })
                    .unwrap_or_else(|| div().into_any_element())
            } else if selected.is_some() && self.destination == Destination::Review {
                self.render_review(&theme, cx)
            } else {
                projects.update(cx, |screen, cx| screen.render_details(cx))
            };
            // No projects column (lote 2, §2.1): the crumb's picker and the
            // palette carry the list, so the content spans the window.
            let row = div().flex_1().min_h(px(0.0)).w_full().flex().child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .h_full()
                    .flex()
                    .flex_col()
                    .bg(theme.colors.content())
                    // Over the material the content is a card: margins on
                    // the free sides, 10 px radius, hairline edge and a
                    // card shadow (Fluent's card pattern; Arc and Zen
                    // frame content the same way).
                    .when(theme.colors.is_glass(), |content| {
                        content
                            .mx(px(SpacingScale::S2))
                            .mb(px(SpacingScale::S2))
                            .rounded(theme.radius.surface())
                            .border_1()
                            .border_color(theme.colors.glass_border_card())
                            .overflow_hidden()
                            .shadow(vec![
                                BoxShadow::new(px(0.0), px(8.0), theme.colors.shadow_low().into())
                                    .blur_radius(px(24.0)),
                                BoxShadow::new(
                                    px(0.0),
                                    px(1.0),
                                    theme.colors.inset_highlight().alpha(0.06).into(),
                                )
                                .inset(),
                            ])
                    })
                    // One bar: the project as breadcrumb (it opens the
                    // project picker), then its destinations.
                    .children(selected.as_ref().map(|project| {
                        div()
                            .relative()
                            .h(px(PROJECT_BAR_HEIGHT))
                            .flex_none()
                            .px(px(SpacingScale::S3))
                            .flex()
                            .items_center()
                            .gap(px(SpacingScale::S1))
                            .border_b_1()
                            .border_color(theme.colors.hairline_divider())
                            .child(self.project_crumb(project.name().to_owned(), cx))
                            .child(
                                text_style(div(), TypeScale::BODY_SMALL)
                                    .text_color(theme.colors.text_disabled())
                                    .child("/"),
                            )
                            .child(
                                // The selection is one plate behind the
                                // row, gliding to the chosen tab.
                                div()
                                    .relative()
                                    .flex_none()
                                    .children(tab_frame.map(|frame| {
                                        div()
                                            .absolute()
                                            .top_0()
                                            .h(px(ControlSize::SM))
                                            .left(px(frame.left))
                                            .w(px(frame.width))
                                            .rounded(theme.radius.control())
                                            .bg(theme.colors.selection())
                                    }))
                                    .child(
                                        div()
                                            .on_children_prepainted(measure_tabs)
                                            .id("project-destinations")
                                            .flex()
                                            .gap(px(SpacingScale::S1))
                                            .role(Role::TabList)
                                            .children(
                                                TAB_ORDER.iter().map(|destination| {
                                                    self.nav_tab(*destination, cx)
                                                }),
                                            ),
                                    ),
                            )
                            .child(div().flex_1())
                            .children(self.capture_pill(cx))
                            .children(panel.take().map(|panel| {
                                deferred(
                                    div()
                                        .id("project-panel")
                                        .absolute()
                                        .top(px(PROJECT_BAR_HEIGHT - 4.0))
                                        .left(px(SpacingScale::S3))
                                        .rounded(theme.radius.surface())
                                        .border_1()
                                        .border_color(theme.colors.hairline_divider())
                                        .bg(theme.colors.floating())
                                        .shadow(crate::ui::material::elevation(
                                            &theme,
                                            crate::ui::material::Elevation::Floating,
                                        ))
                                        .occlude()
                                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                            this.dismiss_project_panel(cx);
                                            cx.notify();
                                        }))
                                        .child(match panel_exit {
                                            None => menu_in(
                                                "project-panel-in",
                                                -4.0,
                                                div().child(panel),
                                            )
                                            .into_any_element(),
                                            Some(t) => menu_out(
                                                "project-panel-out",
                                                -4.0,
                                                t,
                                                div().child(panel),
                                            )
                                            .into_any_element(),
                                        }),
                                )
                                .with_priority(1)
                            }))
                    }))
                    .child(fade_in(
                        div().flex_1().min_h(px(0.0)).child(content),
                        ElementId::Name(
                            format!(
                                "content-{:?}-{}",
                                self.destination,
                                selected
                                    .as_ref()
                                    .map(|project| project.id().as_str())
                                    .unwrap_or("none")
                            )
                            .into(),
                        ),
                    )),
            );
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(row)
                .child(status_bar)
                .into_any_element()
        } else {
            match self.startup_error.clone() {
                Some(error) => self.render_startup_error(&theme, &error, cx),
                None => div().into_any_element(),
            }
        };

        let palette = self.render_palette(cx);
        let theme_menu = self.render_theme_menu(cx);
        // The background image, already blurred and darkened, under every
        // surface; the surfaces are glass over it (`Theme::current`).
        let chrome = theme.colors.chrome();
        let wallpaper = crate::ui::wallpaper::current(cx).map(|image| {
            div()
                .absolute()
                .inset_0()
                .child(
                    gpui::img(image)
                        .size_full()
                        .object_fit(gpui::ObjectFit::Cover),
                )
                // The frame's tint, once, over the whole image: title bar,
                // status bar and the gutter around the content card share it.
                .child(div().absolute().inset_0().bg(chrome))
                // A fine grain over the image (tiled; GPUI has no repeat).
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .overflow_hidden()
                        .flex()
                        .flex_wrap()
                        .opacity(0.6)
                        .children((0..GRAIN_TILES).map(|_| {
                            gpui::img(crate::ui::wallpaper::grain())
                                .flex_none()
                                .size(px(crate::ui::wallpaper::GRAIN_TILE))
                        })),
                )
        });
        let assistant_panel = self
            .assistant
            .update(cx, |assistant, cx| assistant.render_panel(cx))
            .map(|panel| {
                // Rising from the mascot's corner, over the status bar.
                deferred(
                    div()
                        .absolute()
                        .left(px(SpacingScale::S3))
                        .bottom(px(STATUS_BAR_HEIGHT + SpacingScale::S2))
                        .child(panel),
                )
                .with_priority(2)
            });
        div()
            .id("xemnas-shell")
            .role(Role::Application)
            .aria_label("xemnas")
            .size_full()
            .flex()
            .flex_col()
            // Over the material the frame tint is painted once, for the whole
            // window: title bar, status bar and the gutter around the content card
            // are one surface, so no strip shows raw material beside a tinted one.
            .bg(if wallpaper.is_some() {
                // Under the image: the canvas, never the translucent chrome.
                theme.colors.canvas()
            } else if theme.colors.is_glass() {
                theme.colors.chrome()
            } else {
                theme.colors.canvas()
            })
            .font_family(Theme::font_interface())
            .text_color(theme.colors.text_primary())
            .track_focus(&self.focus)
            .key_context("xemnas")
            .on_action(cx.listener(Self::on_tab_next))
            .on_action(cx.listener(Self::on_tab_prev))
            .on_action(cx.listener(Self::on_focus_search))
            .on_action(
                cx.listener(|this, _: &TogglePalette, window, cx| this.toggle_palette(window, cx)),
            )
            .on_action(cx.listener(|this, _: &ToggleProjectPicker, window, cx| {
                this.toggle_project_picker(window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleFocusMode, _, cx| this.toggle_focus_mode(cx)))
            .on_action(cx.listener(|this, _: &GoReview, window, cx| {
                this.switch_to(Destination::Review, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoContext, window, cx| {
                this.switch_to(Destination::Context, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoOverview, window, cx| {
                this.switch_to(Destination::Overview, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoMap, window, cx| {
                this.switch_to(Destination::Map, window, cx)
            }))
            .on_action(cx.listener(|this, _: &GoDecisions, window, cx| {
                this.switch_to(Destination::Decisions, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NextItem, window, cx| this.on_move(1, window, cx)))
            .on_action(cx.listener(|this, _: &PrevItem, window, cx| this.on_move(-1, window, cx)))
            .on_action(
                cx.listener(|this, _: &RejectItem, window, cx| this.on_review_key(0, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SnoozeItem, window, cx| this.on_review_key(1, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &AdjustItem, window, cx| this.on_review_key(2, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &ConfirmItem, window, cx| this.on_review_key(3, window, cx)),
            )
            .on_action(cx.listener(|this, _: &ReviewEffect, window, cx| {
                this.on_review_view(ReviewView::Effect, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReviewAccepted, window, cx| {
                this.on_review_view(ReviewView::Accepted, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReviewToday, window, cx| {
                this.on_review_view(ReviewView::Today, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReviewClose, window, cx| {
                this.on_review_view(ReviewView::Close, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReviewPrevSource, window, cx| {
                this.on_review_view(ReviewView::PrevSource, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ReviewNextSource, window, cx| {
                this.on_review_view(ReviewView::NextSource, window, cx)
            }))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.project_panel.is_open() {
                    this.close_project_panel(window, cx);
                    cx.stop_propagation();
                }
            }))
            .relative()
            .children(wallpaper)
            .child(title)
            .child(div().flex_1().min_h(px(0.0)).overflow_hidden().child(body))
            .children(assistant_panel)
            .children(theme_menu)
            .children(palette)
            .children(self.opening_mark(cx))
    }
}

/// Client-side Windows caption controls; GPUI forwards their hitboxes to the OS.
/// The system performs minimize, maximize/restore and close, including Snap Layouts.
fn window_controls(theme: &Theme, maximized: bool) -> impl IntoElement {
    div()
        .flex()
        .flex_none()
        .h_full()
        .font_family("Segoe Fluent Icons")
        .child(caption_button(
            theme,
            "window-minimize",
            t::minimize(),
            "\u{e921}",
            WindowControlArea::Min,
            false,
        ))
        .child(caption_button(
            theme,
            "window-maximize",
            if maximized {
                t::restore()
            } else {
                t::maximize()
            },
            if maximized { "\u{e923}" } else { "\u{e922}" },
            WindowControlArea::Max,
            false,
        ))
        .child(caption_button(
            theme,
            "window-close",
            t::close(),
            "\u{e8bb}",
            WindowControlArea::Close,
            true,
        ))
}

fn caption_button(
    theme: &Theme,
    id: &'static str,
    label: &'static str,
    glyph: &'static str,
    area: WindowControlArea,
    destructive: bool,
) -> impl IntoElement {
    let hover = if destructive {
        theme.colors.status_danger()
    } else {
        theme.colors.hover_veil()
    };
    div()
        .id(id)
        .w(px(46.0))
        .h_full()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(10.0))
        .text_color(theme.colors.text_secondary())
        .hover(move |style| style.bg(hover).text_color(theme.colors.text_primary()))
        .window_control_area(area)
        .role(Role::Button)
        .aria_label(label)
        .child(glyph)
}

#[cfg(test)]
mod navigation_lifecycle_tests {
    use super::*;
    #[test]
    fn replacing_context_with_settings_retires_only_the_visible_surface() {
        assert!(context_surface_visible(Destination::Context, false));
        assert!(!context_surface_visible(Destination::Context, true));
        assert!(!context_surface_visible(Destination::Decisions, false));
        assert!(!context_surface_visible(Destination::Map, false));
    }

    #[test]
    fn a_picker_row_more_turns_the_popover_into_properties() {
        let mut panel = Popup::default();
        panel.open(ProjectPopover::Picker);
        project_properties_requested(&mut panel);
        assert!(matches!(panel.as_open(), Some(ProjectPopover::Properties)));
        let mut closed: Popup<ProjectPopover> = Popup::default();
        project_properties_requested(&mut closed);
        assert!(closed.get().is_none(), "a closed popover stays closed");
    }

    #[test]
    fn ctrl_f_on_the_map_goes_to_the_map_search() {
        assert_eq!(search_target(Destination::Map), Destination::Map);
        assert_eq!(
            search_target(Destination::Decisions),
            Destination::Decisions
        );
        assert_eq!(search_target(Destination::Context), Destination::Review);
        assert_eq!(search_target(Destination::Overview), Destination::Review);
    }

    #[test]
    fn every_map_entity_and_page_reaches_the_palette() {
        let entities = vec![
            ("c1".to_owned(), "jobs".to_owned(), IconName::Component),
            ("t1".to_owned(), "Rust".to_owned(), IconName::Cpu),
        ];
        let items = map_palette_items(entities.clone());
        for page in MapPage::ALL {
            assert!(items
                .iter()
                .any(|item| matches!(item.command, Command::MapPage(p) if p == page)));
        }
        for (id, name, _) in entities {
            let item = items
                .iter()
                .find(|item| matches!(&item.command, Command::MapEntity(found) if *found == id))
                .expect("entity in the palette");
            assert_eq!(item.label, name);
        }
    }
}
