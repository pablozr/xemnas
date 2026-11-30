//! Versioned decision documents with an independent chronological index.
use super::format::{relative, short_date};
use super::{
    decision_editor::{DecisionEditor, RevisionEvent},
    evidence::{self, SourceLines},
};
use crate::i18n::decisions as text;
use crate::ui::controls::{action_button, button_foreground, icon_action, ButtonKind};
use crate::ui::{
    glass::focus_ring,
    icons::{icon, IconName},
    list::{scroll_thumb, ScrollMemory},
    motion::{menu_in, menu_out},
    patterns::{
        count_chip, empty_panel, error_banner, fade_in, hover_tint, mark_selected, menu_item,
        menu_panel, panel_title, reading_title, section_header, section_label, skeleton_list,
        status_pill, toast, track_hover, word_wrapped, READING_WIDTH, TOAST_DURATION,
    },
    popup::{reap, Popup},
    scene::garden::{Garden, Lantern},
    scene::{scene_canvas, scene_time},
    search_field::{SearchChanged, SearchField},
    theme::{text_style, Theme},
    tokens::{SpacingScale, TypeScale},
    tooltip::tooltip,
};

use application::claims::ClaimStore;
use application::decisions::{
    DecisionDetail, DecisionFilter, DecisionPage, DecisionSearchHit, DecisionSource,
    DecisionStatus, DecisionStore, DecisionSummary, Decisions, SearchQuery,
};
use application::export::{Export, ExportDocument, ExportError, ExportFormat};
use application::graph::{DecisionParts, GraphStore, KnowledgeGraph};
use application::inbox::InboxStore;
use application::projects::ProjectRepository;
use application::relations::{DecisionRelations, RelationDirection, RelationStore};
use domain::relations::RelationKind;
use gpui::prelude::*;
use gpui::{
    deferred, div, list, px, AnyElement, ClipboardItem, Context, Entity, FocusHandle, Focusable,
    ListAlignment, ListState, Render, Role, Subscription, Window,
};
use std::{collections::BTreeMap, path::PathBuf, rc::Rc, sync::Arc, time::Duration};

/// What the Decisions screen reads: decisions with their sources and
/// relations, and the map, for the parts of the project.
pub trait DecisionsStores:
    DecisionStore + InboxStore + RelationStore + GraphStore + ClaimStore + ProjectRepository
{
}

impl<T> DecisionsStores for T where
    T: DecisionStore + InboxStore + RelationStore + GraphStore + ClaimStore + ProjectRepository
{
}

/// Decisions loaded per page of the index.
const PAGE: usize = 50;
/// Room one index row takes, and a month heading, in the estimate the garden
/// uses to know what the list leaves.
const ROW_HEIGHT: f32 = 84.0;
const MONTH_HEIGHT: f32 = 40.0;
/// Rows the garden of the index needs to hold every lantern whole, and the
/// height of the reference (35 rows).
const GARDEN_MIN_ROWS: f32 = 20.0;
const GARDEN_ROWS: f32 = 35.0;
/// What the window spends around the list besides the garden: the window bars,
/// the status bar, and the index header and summary footer.
const INDEX_CHROME: f32 = 324.0;

struct Backend<S> {
    decisions: Decisions<S>,
    export: Export<S>,
    relations: DecisionRelations<S>,
    graph: KnowledgeGraph<S>,
}
/// A relation of the open decision, with the other decision's question.
#[derive(Clone)]
struct LinkItem {
    kind: RelationKind,
    direction: RelationDirection,
    other_id: String,
    question: String,
    superseded: bool,
}
/// One line of the index, by key: the entry itself is read from the screen's
/// data only when the line scrolls into view.
#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexItem {
    /// The heading of the month of the row at this position.
    Month(usize),
    /// A confirmed decision, by position in the loaded rows.
    Row(usize),
    /// A search hit, by position.
    Hit(usize),
    /// The button that loads the next page.
    More,
    Skeleton,
    Empty,
}

/// Height the index rows and month headings need, so the list keeps its room
/// before the garden gets any (`spec-lote2.md` §3.2).
fn index_estimate(items: &[IndexItem]) -> f32 {
    items
        .iter()
        .map(|item| match item {
            IndexItem::Month(_) => MONTH_HEIGHT,
            _ => ROW_HEIGHT,
        })
        .sum()
}

/// Rows of the garden that fit once the list keeps what its rows need: the
/// list has priority and the art is whole or absent (`spec-lote2.md` §3.2).
fn garden_rows_for(viewport: f32, list_need: f32) -> f32 {
    let room = viewport - INDEX_CHROME - list_need;
    (room / crate::ui::scene::CELL_HEIGHT)
        .floor()
        .clamp(0.0, GARDEN_ROWS)
}

/// Whether the garden appears: it needs [`GARDEN_MIN_ROWS`] whole rows below
/// the room the list keeps.
fn garden_shown(viewport: f32, list_need: f32) -> bool {
    garden_rows_for(viewport, list_need) >= GARDEN_MIN_ROWS
}
struct IndexEntry {
    id: String,
    question: String,
    meta: String,
    version: Option<i64>,
    status: Option<DecisionStatus>,
}
enum Outcome {
    /// A page of the index; a fresh load also brings the parts of the
    /// project (`None` when they could not be read: the filter hides).
    Page(
        Result<DecisionPage, String>,
        bool,
        Option<Arc<DecisionParts>>,
    ),
    Search(Result<Vec<DecisionSearchHit>, String>),
    Detail(Result<(DecisionDetail, Vec<DecisionSource>), String>),
    Revised(Result<(DecisionDetail, Vec<DecisionSource>), String>),
    Preview(Result<ExportDocument, String>),
    Saved(Result<Option<String>, ExportError>, Option<PathBuf>),
    Links(String, Vec<LinkItem>),
    Linked(Result<&'static str, String>),
}
#[derive(Clone)]
enum Action {
    Document,
    History,
    Version(i64),
    Select(String),
    More,
    Retry,
    Revise,
    Export(ExportFormat),
    CloseExport,
    SaveExport(bool),
    CopySource,
    ExpandSource,
    Source(usize),
    Context(usize),
    Filter,
    Relate(Option<RelationKind>),
    Link(String),
    /// Opens or closes the menu of parts.
    PartMenu,
    /// Narrows the index to one part (`None`: every part).
    Part(Option<String>),
}

/// All storage work runs off the UI thread; project/query generations reject stale reads.
pub struct DecisionsScreen<S: DecisionsStores + Send + 'static> {
    /// Row under the pointer, driving the hover spring.
    hovered: Option<String>,
    /// What the index shows, as cheap keys, and the virtual list that builds
    /// only the rows in view.
    index_items: Vec<IndexItem>,
    index_list: ListState,
    index_scroll: ScrollMemory,
    backend: Option<Backend<S>>,
    project: Option<String>,
    generation: u64,
    busy: bool,
    loaded: bool,
    query: String,
    search: Entity<SearchField>,
    _search_subscription: Subscription,
    rows: Vec<DecisionSummary>,
    hits: Vec<DecisionSearchHit>,
    cursor: Option<String>,
    all_statuses: bool,
    selected: Option<String>,
    detail: Option<DecisionDetail>,
    sources: Vec<DecisionSource>,
    lines: Vec<Option<SourceLines>>,
    source: usize,
    expanded: bool,
    contexts: [bool; 4],
    history: bool,
    version: Option<i64>,
    editor: Option<Entity<DecisionEditor>>,
    editor_subscription: Option<Subscription>,
    preview: Option<ExportDocument>,
    overwrite: Option<PathBuf>,
    error: Option<String>,
    notice: Option<String>,
    /// Notice whose dismissal timer is already running.
    notice_scheduled: Option<String>,
    focus: BTreeMap<String, FocusHandle>,
    reader_focus: FocusHandle,
    restore_focus: bool,
    /// Relations of the open decision, once loaded.
    links: Option<Vec<LinkItem>>,
    /// The relation kind being created, while the picker is open.
    relating: Option<RelationKind>,
    /// The parts of the project with their decisions in force, once read.
    parts: Option<Arc<DecisionParts>>,
    /// The part the index is narrowed to (entity id).
    part: Option<String>,
    /// The menu of parts under the filter control.
    part_menu: Popup<()>,
    /// Moves focus into the menu (or back to its trigger) on the next frame.
    part_focus: Option<bool>,
    /// A demo or palette route waiting for the parts to load: `parts` opens
    /// the menu, `part:<name>` narrows the index.
    pending_route: Option<String>,
}
impl<S: DecisionsStores + Send + 'static> DecisionsScreen<S> {
    /// Mounts the persistent document reader and its project-scoped search.
    pub fn new(
        cx: &mut Context<Self>,
        decisions: Decisions<S>,
        export: Export<S>,
        relations: DecisionRelations<S>,
        graph: KnowledgeGraph<S>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut field = SearchField::new(cx);
            field.set_width(240.0);
            field.set_context(text::search_context(), cx);
            field
        });
        let subscription = cx.subscribe(&search, |this, _, event: &SearchChanged, cx| {
            if this.editor.is_some() || this.preview.is_some() {
                return;
            }
            this.query = event.0.clone();
            this.generation += 1;
            this.clear_document();
            this.rows.clear();
            this.hits.clear();
            this.cursor = None;
            this.loaded = false;
            let generation = this.generation;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(220))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.generation == generation {
                        this.refresh(cx);
                    }
                });
            })
            .detach();
            cx.notify();
        });
        let index_scroll = ScrollMemory::default();
        let index_list = ListState::new(0, ListAlignment::Top, px(480.0));
        index_scroll.attach(&index_list);
        Self {
            hovered: None,
            index_items: Vec::new(),
            index_list,
            index_scroll,
            backend: Some(Backend {
                decisions,
                export,
                relations,
                graph,
            }),
            project: None,
            generation: 0,
            busy: false,
            loaded: false,
            query: String::new(),
            search,
            _search_subscription: subscription,
            rows: Vec::new(),
            hits: Vec::new(),
            cursor: None,
            all_statuses: false,
            selected: None,
            detail: None,
            sources: Vec::new(),
            lines: Vec::new(),
            source: 0,
            expanded: false,
            contexts: [true, false, false, false],
            history: false,
            version: None,
            editor: None,
            editor_subscription: None,
            preview: None,
            overwrite: None,
            error: None,
            notice: None,
            notice_scheduled: None,
            focus: BTreeMap::new(),
            reader_focus: cx.focus_handle(),
            restore_focus: false,
            links: None,
            relating: None,
            parts: None,
            part: None,
            part_menu: Popup::default(),
            part_focus: None,
            pending_route: None,
        }
    }
    /// Focuses the index search while the reader is active.
    pub fn focus_search(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() || self.preview.is_some() {
            return;
        }
        window.focus(&self.search.read(cx).focus_handle(cx), cx);
    }
    fn clear_document(&mut self) {
        self.selected = None;
        self.detail = None;
        self.sources.clear();
        self.lines.clear();
        self.version = None;
        self.history = false;
        self.editor = None;
        self.editor_subscription = None;
        self.preview = None;
        self.overwrite = None;
        self.expanded = false;
        self.links = None;
        self.relating = None;
    }
    /// Loads the relations of the open decision in a second pass, so the
    /// document shows as soon as it is read.
    fn load_links(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.selected.clone() else {
            return;
        };
        self.run(cx, move |backend| {
            let links = backend
                .relations
                .of(&id)
                .map(|views| {
                    views
                        .into_iter()
                        .map(|view| {
                            let other = backend.decisions.detail(&view.other_id).ok();
                            LinkItem {
                                kind: view.kind,
                                direction: view.direction,
                                question: other
                                    .as_ref()
                                    .map(|detail| detail.summary.question.clone())
                                    .unwrap_or_else(|| text::unavailable_decision().into()),
                                superseded: other.is_some_and(|detail| {
                                    detail.summary.status == DecisionStatus::Superseded
                                }),
                                other_id: view.other_id,
                            }
                        })
                        .collect()
                })
                .unwrap_or_else(|error| {
                    tracing::error!(error = %error, operation = "relations", "list failed");
                    Vec::new()
                });
            Outcome::Links(id, links)
        });
    }
    /// Clears cross-project state before loading the selected project's records.
    pub fn set_project(&mut self, project: Option<String>, cx: &mut Context<Self>) {
        if self.project == project {
            return;
        }
        self.project = project;
        self.generation += 1;
        self.query.clear();
        self.rows.clear();
        self.hits.clear();
        self.cursor = None;
        self.clear_document();
        self.loaded = false;
        self.error = None;
        self.notice = None;
        self.parts = None;
        self.part = None;
        self.close_part_menu(cx);
        self.search.update(cx, |field, cx| {
            field.set_context(text::search_context(), cx)
        });
        self.refresh(cx);
    }
    /// The part the index is narrowed to, when its parts are loaded.
    fn active_part(&self) -> Option<&application::graph::PartCount> {
        self.parts.as_ref()?.part(self.part.as_deref()?)
    }
    /// The decisions of the active part, newest first.
    fn part_ids(&self) -> Option<Arc<[String]>> {
        let part = self.part.as_deref()?;
        let parts = self.parts.as_ref()?;
        Some(parts.decisions_of(part).into())
    }
    /// Narrows the index to one part (or back to every part) and reloads it.
    pub fn choose_part(&mut self, part: Option<String>, cx: &mut Context<Self>) {
        if self.editor.is_some() || self.preview.is_some() {
            return;
        }
        self.close_part_menu(cx);
        self.part_focus = Some(false);
        if self.part == part {
            cx.notify();
            return;
        }
        self.part = part;
        self.generation += 1;
        self.rows.clear();
        self.hits.clear();
        self.cursor = None;
        self.clear_document();
        self.loaded = false;
        self.refresh(cx);
        cx.notify();
    }
    /// Opens the menu of parts with the focus on the chosen one.
    pub fn open_part_menu(&mut self, cx: &mut Context<Self>) {
        if self.parts.is_none() || self.editor.is_some() || self.preview.is_some() {
            return;
        }
        self.part_menu.open(());
        self.part_focus = Some(true);
        cx.notify();
    }
    fn close_part_menu(&mut self, cx: &mut Context<Self>) {
        if self.part_menu.begin_close() {
            reap(cx, |screen: &mut Self| &mut screen.part_menu);
        }
    }
    /// Parts for the command palette: id, name and decisions in force.
    pub fn palette_parts(&self) -> Vec<(String, String, usize)> {
        self.parts
            .iter()
            .flat_map(|parts| parts.parts.iter())
            .map(|part| (part.entity_id.clone(), part.name.clone(), part.decisions))
            .collect()
    }
    /// Opens a route (`parts`, `part:<name>`) once the parts are loaded.
    pub fn open_route(&mut self, route: String, cx: &mut Context<Self>) {
        self.pending_route = Some(route);
        self.apply_route(cx);
    }
    fn apply_route(&mut self, cx: &mut Context<Self>) {
        let Some(parts) = self.parts.clone() else {
            return;
        };
        let Some(route) = self.pending_route.take() else {
            return;
        };
        if route == "parts" {
            self.open_part_menu(cx);
        } else if let Some(name) = route.strip_prefix("part:") {
            let id = parts
                .parts
                .iter()
                .find(|part| part.name.eq_ignore_ascii_case(name) || part.entity_id == name)
                .map(|part| part.entity_id.clone());
            if id.is_some() {
                self.choose_part(id, cx);
            }
        }
    }
    /// Reloads the current index after returning from candidate review.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.busy || self.project.is_none() || self.editor.is_some() || self.preview.is_some() {
            return;
        }
        self.page(false, cx);
    }
    fn page(&mut self, append: bool, cx: &mut Context<Self>) {
        if self.project.is_none() || self.busy {
            return;
        }
        let project = self.project.clone();
        let query = self.query.clone();
        let part_ids = self.part_ids();
        if !query.trim().is_empty() {
            self.run(cx, move |backend| {
                let hits = backend.decisions.search(&SearchQuery {
                    query,
                    project_id: project,
                    limit: PAGE,
                });
                Outcome::Search(
                    hits.map(|mut hits| {
                        // Within a part, only the hits that belong to it.
                        if let Some(ids) = &part_ids {
                            hits.retain(|hit| ids.contains(&hit.decision_id));
                        }
                        hits
                    })
                    .map_err(|_| {
                        "Não foi possível buscar. Use palavras da pergunta, escolha ou \
                         justificativa."
                            .into()
                    }),
                )
            });
        } else {
            let cursor = if append { self.cursor.clone() } else { None };
            let statuses = if self.all_statuses {
                vec![DecisionStatus::Accepted, DecisionStatus::Superseded]
            } else {
                vec![DecisionStatus::Accepted]
            };
            let part = self.part.clone();
            let known = self.parts.clone();
            self.run(cx, move |backend| {
                // A fresh load reads the parts again: a new decision or link
                // changes their counts.
                let parts = if append {
                    known
                } else {
                    let project = project.as_deref().unwrap_or_default();
                    match backend.graph.decision_parts(project, None) {
                        Ok(parts) => Some(Arc::new(parts)),
                        Err(error) => {
                            tracing::error!(
                                code = error.code(),
                                operation = "decision_parts",
                                "parts failed"
                            );
                            None
                        }
                    }
                };
                let failed = || text::load_failed().to_owned();
                let page = match (part, &parts) {
                    (Some(part), Some(parts)) => backend
                        .decisions
                        .list_ids(parts.decisions_of(&part), cursor.as_deref(), PAGE)
                        .map_err(|_| failed()),
                    (Some(_), None) => Err(failed()),
                    (None, _) => backend
                        .decisions
                        .list(&DecisionFilter {
                            project_id: project,
                            cursor,
                            statuses,
                            limit: PAGE,
                        })
                        .map_err(|_| failed()),
                };
                Outcome::Page(page, append, parts)
            });
        }
    }
    fn select(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy || self.editor.is_some() || self.preview.is_some() {
            return;
        }
        self.clear_document();
        self.selected = Some(id.clone());
        let project = self.project.clone();
        self.run(cx, move |backend| {
            Outcome::Detail(load_document(&backend.decisions, &id, project.as_deref()))
        });
    }
    fn install(&mut self, detail: DecisionDetail, sources: Vec<DecisionSource>) {
        self.selected = Some(detail.summary.decision_id.clone());
        self.lines = sources
            .iter()
            .map(|source| source.artifact.as_ref().map(SourceLines::new))
            .collect();
        self.detail = Some(detail);
        self.sources = sources;
        self.source = 0;
        self.version = None;
        self.history = false;
    }
    fn run(
        &mut self,
        cx: &mut Context<Self>,
        operation: impl FnOnce(&Backend<S>) -> Outcome + Send + 'static,
    ) {
        let Some(backend) = self.backend.take() else {
            return;
        };
        self.busy = true;
        self.error = None;
        if let Some(editor) = &self.editor {
            editor.update(cx, |editor, cx| editor.set_busy(true, cx));
        }
        let generation = self.generation;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (backend, outcome) = cx
                .background_executor()
                .spawn(async move {
                    let outcome = operation(&backend);
                    (backend, outcome)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.backend = Some(backend);
                this.busy = false;
                if let Some(editor) = &this.editor {
                    editor.update(cx, |editor, cx| editor.set_busy(false, cx));
                }
                if generation != this.generation {
                    this.refresh(cx);
                    cx.notify();
                    return;
                }
                match outcome {
                    Outcome::Page(Ok(page), append, parts) => {
                        this.parts = parts;
                        if this.pending_route.is_some() {
                            this.apply_route(cx);
                            if generation != this.generation {
                                cx.notify();
                                return;
                            }
                        }
                        this.loaded = true;
                        if !append {
                            this.rows.clear();
                        }
                        for row in page.decisions {
                            if let Some(old) = this
                                .rows
                                .iter_mut()
                                .find(|old| old.decision_id == row.decision_id)
                            {
                                *old = row;
                            } else {
                                this.rows.push(row);
                            }
                        }
                        this.cursor = page.next_cursor;
                        let next = this
                            .selected
                            .clone()
                            .filter(|id| this.rows.iter().any(|row| row.decision_id == *id))
                            .or_else(|| this.rows.first().map(|row| row.decision_id.clone()));
                        if !append {
                            if let Some(id) = next {
                                this.select(id, cx);
                            } else {
                                this.clear_document();
                            }
                        }
                    }
                    Outcome::Search(Ok(hits)) => {
                        this.hits = hits;
                        this.loaded = true;
                        if let Some(hit) = this.hits.first() {
                            this.select(hit.decision_id.clone(), cx);
                        } else {
                            this.clear_document();
                        }
                    }
                    Outcome::Detail(Ok((detail, sources))) => {
                        this.install(detail, sources);
                        this.load_links(cx);
                    }
                    Outcome::Links(id, links) => {
                        if this.selected.as_deref() == Some(id.as_str()) {
                            this.links = Some(links);
                        }
                    }
                    Outcome::Linked(Ok(message)) => {
                        this.relating = None;
                        this.notice = Some(message.into());
                        this.refresh(cx);
                    }
                    Outcome::Linked(Err(error)) => this.error = Some(error),
                    Outcome::Revised(Ok((detail, sources))) => {
                        for row in &mut this.rows {
                            if row.decision_id == detail.summary.decision_id {
                                *row = detail.summary.clone();
                            }
                        }
                        this.editor = None;
                        this.editor_subscription = None;
                        this.restore_focus = true;
                        this.install(detail, sources);
                        this.load_links(cx);
                        this.notice = Some(text::revision_saved().into());
                    }
                    Outcome::Preview(Ok(document)) => {
                        this.preview = Some(document);
                        this.overwrite = None;
                    }
                    Outcome::Saved(Ok(Some(path)), _) => {
                        this.preview = None;
                        this.overwrite = None;
                        this.restore_focus = true;
                        this.notice = Some(text::exported(&path));
                    }
                    Outcome::Saved(Ok(None), _) => {}
                    Outcome::Saved(Err(ExportError::DestinationExists), path) => {
                        this.overwrite = path;
                    }
                    Outcome::Saved(Err(_), _) => this.error = Some(text::save_file_failed().into()),
                    Outcome::Page(Err(error), _, parts) => {
                        this.parts = parts;
                        this.loaded = true;
                        this.error = Some(error);
                    }
                    Outcome::Search(Err(error))
                    | Outcome::Detail(Err(error))
                    | Outcome::Revised(Err(error))
                    | Outcome::Preview(Err(error)) => {
                        this.loaded = true;
                        this.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    /// Loaded decisions for the command palette: id and question.
    pub fn palette_rows(&self) -> Vec<(String, String)> {
        self.rows
            .iter()
            .map(|row| (row.decision_id.clone(), row.question.clone()))
            .collect()
    }

    /// Opens a loaded decision from the command palette.
    pub fn open_decision(&mut self, id: String, cx: &mut Context<Self>) {
        self.history = false;
        self.version = None;
        self.select(id, cx);
    }

    /// Moves the index selection (loaded rows, or search hits while searching).
    pub fn move_selection(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if self.editor.is_some() || self.preview.is_some() {
            return;
        }
        let ids: Vec<String> = if !self.searching() {
            self.rows
                .iter()
                .map(|row| row.decision_id.clone())
                .collect()
        } else {
            self.hits
                .iter()
                .map(|hit| hit.decision_id.clone())
                .collect()
        };
        if ids.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|id| ids.iter().position(|row| row == id));
        let next = match current {
            Some(index) => (index as isize + delta).clamp(0, ids.len() as isize - 1) as usize,
            None => 0,
        };
        let id = ids[next].clone();
        if let Some(focus) = self.focus.get(&format!("row-{id}")).cloned() {
            window.focus(&focus, cx);
        }
        self.select(id, cx);
    }

    fn act(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        window.focus(&self.reader_focus, cx);
        self.notice = None;
        match action {
            Action::Select(id) => self.select(id, cx),
            Action::More => {
                if self.cursor.is_some() {
                    self.page(true, cx);
                }
            }
            Action::Retry => self.refresh(cx),
            Action::Document => {
                self.history = false;
                self.version = None;
            }
            Action::History => {
                self.history = true;
                self.version = None;
            }
            Action::Version(version) => {
                self.version = Some(version);
                self.history = false;
            }
            Action::Context(index) => self.contexts[index] = !self.contexts[index],
            Action::Source(index) => {
                self.source = index;
                self.expanded = false;
            }
            Action::ExpandSource => self.expanded = !self.expanded,
            Action::CopySource => {
                if let Some(artifact) = self
                    .sources
                    .get(self.source)
                    .and_then(|source| source.artifact.as_ref())
                {
                    cx.write_to_clipboard(ClipboardItem::new_string(artifact.content.clone()));
                    self.notice = Some(text::excerpt_copied().into());
                }
            }
            Action::Relate(kind) => self.relating = kind,
            Action::Link(target) => {
                let (Some(kind), Some(source)) = (self.relating, self.selected.clone()) else {
                    return;
                };
                self.run(cx, move |backend| {
                    let linked = match kind {
                        RelationKind::Supersedes => backend.relations.supersede(&source, &target),
                        _ => backend.relations.relate(&source, &target, kind),
                    };
                    Outcome::Linked(linked.map(|_| relation_notice(kind)).map_err(|error| {
                        match error {
                            application::decisions::DecisionsError::InvalidRelation(reason) => {
                                text::relation_not_allowed(&reason)
                            }
                            application::decisions::DecisionsError::Conflict => {
                                text::relation_conflict().into()
                            }
                            _ => text::relation_failed().into(),
                        }
                    }))
                });
            }
            Action::PartMenu => {
                if self.part_menu.take_press_was_open() || self.part_menu.is_open() {
                    self.close_part_menu(cx);
                    self.part_focus = Some(false);
                } else {
                    self.open_part_menu(cx);
                }
            }
            Action::Part(part) => self.choose_part(part, cx),
            Action::Filter => {
                if self.editor.is_some()
                    || self.preview.is_some()
                    || self.searching()
                    || self.part.is_some()
                {
                    return;
                }
                self.all_statuses = !self.all_statuses;
                self.refresh(cx);
            }
            Action::CloseExport => {
                self.preview = None;
                self.overwrite = None;
            }
            Action::Export(format) => {
                if let Some(detail) = &self.detail {
                    if self.version.is_some() {
                        return;
                    }
                    let id = detail.summary.decision_id.clone();
                    self.run(cx, move |backend| {
                        Outcome::Preview(
                            backend
                                .export
                                .preview(&id, format)
                                .map_err(|_| text::export_prepare_failed().into()),
                        )
                    });
                }
            }
            Action::SaveExport(overwrite) => {
                let Some(document) = self.preview.clone() else {
                    return;
                };
                let chosen = if overwrite {
                    self.overwrite.clone()
                } else {
                    None
                };
                if overwrite && chosen.is_none() {
                    return;
                }
                self.run(cx, move |backend| {
                    let extension = if document.format == ExportFormat::Markdown {
                        "md"
                    } else {
                        "json"
                    };
                    let destination = chosen.or_else(|| {
                        rfd::FileDialog::new()
                            .set_title(text::export_dialog_title())
                            .add_filter(text::export_dialog_filter(), &[extension])
                            .set_file_name(format!(
                                "{}-{}.{}",
                                text::export_file_prefix(),
                                document.decision_id,
                                extension
                            ))
                            .save_file()
                    });
                    let Some(path) = destination else {
                        return Outcome::Saved(Ok(None), None);
                    };
                    Outcome::Saved(
                        backend
                            .export
                            .write(&document, &path, overwrite)
                            .map(|result| Some(result.path)),
                        Some(path),
                    )
                });
            }
            Action::Revise => {
                let Some(detail) = self.detail.clone() else {
                    return;
                };
                if self.version.is_some() {
                    return;
                }
                let id = detail.summary.decision_id.clone();
                let project = self.project.clone();
                let expected = detail.summary.version;
                let editor = cx.new(|cx| DecisionEditor::new(&detail, cx));
                window.focus(&editor.read(cx).initial_focus(cx), cx);
                self.editor_subscription = Some(cx.subscribe(
                    &editor,
                    move |this, _, event: &RevisionEvent, cx| {
                        if this.busy {
                            return;
                        }
                        match event {
                            RevisionEvent::Cancel => {
                                this.editor = None;
                                this.editor_subscription = None;
                                this.restore_focus = true;
                            }
                            RevisionEvent::Save(edits) => {
                                let id = id.clone();
                                let project = project.clone();
                                let edits = edits.clone();
                                this.run(cx, move |backend| {
                                    let result = backend
                                        .decisions
                                        .revise_version(&id, expected, edits)
                                        .map_err(|_| text::revise_failed().to_owned())
                                        .and_then(|_| {
                                            load_document(
                                                &backend.decisions,
                                                &id,
                                                project.as_deref(),
                                            )
                                        });
                                    Outcome::Revised(result)
                                });
                            }
                        }
                        cx.notify();
                    },
                ));
                self.editor = Some(editor);
            }
        }
        cx.notify();
    }
    fn button(
        &mut self,
        id: String,
        label: String,
        action: Action,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Theme::current(cx);
        let focus = self
            .focus
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let key_action = action.clone();
        let primary = matches!(action, Action::Revise | Action::SaveExport(_));
        // A section with a single item shows open without a chevron (`§5`).
        let disclosure = if let Action::Context(index) = action {
            Some((self.contexts[index], self.context_single(index)))
        } else {
            None
        };
        let counted = matches!(
            action,
            Action::History | Action::Context(_) | Action::PartMenu
        );
        let menu_trigger = matches!(action, Action::PartMenu);
        let (caption, count) = if counted {
            label
                .rsplit_once('·')
                .map(|(caption, count)| (caption.trim().to_owned(), Some(count.trim().to_owned())))
                .unwrap_or((label.clone(), None))
        } else {
            (label.clone(), None)
        };
        let kind = if primary {
            ButtonKind::Primary
        } else if matches!(action, Action::Export(_) | Action::More | Action::Retry) {
            ButtonKind::Secondary
        } else {
            ButtonKind::Ghost
        };
        let foreground = if selected && kind == ButtonKind::Ghost && !self.busy {
            t.colors.text_primary()
        } else {
            button_foreground(&t, kind, !self.busy)
        };
        let glyph = match &action {
            Action::Document => Some(IconName::Decision),
            Action::History => Some(IconName::Clock),
            Action::Context(0) => Some(IconName::Target),
            Action::Context(1) => Some(IconName::CheckCircle),
            Action::Context(2) => Some(IconName::Activity),
            Action::Context(_) => Some(IconName::Rotate),
            Action::Filter => Some(IconName::Filter),
            Action::PartMenu => Some(IconName::Component),
            Action::Part(None) => Some(IconName::Close),
            Action::Relate(Some(_)) if id == "relate-open" => Some(IconName::Plus),
            Action::ExpandSource => Some(IconName::Expand),
            Action::Revise => Some(IconName::Edit),
            Action::CopySource => Some(IconName::Copy),
            Action::Export(_) if id == "export-open" => Some(IconName::Export),
            _ => None,
        };
        let glyph_icon = glyph.map(|glyph| icon(glyph, 14.0, foreground));
        action_button(&t, id, kind, !self.busy)
            .when(selected && kind == ButtonKind::Ghost, |button| {
                button.bg(t.colors.selection()).text_color(foreground)
            })
            .aria_label(label.clone())
            .aria_selected(selected)
            .track_focus(&focus)
            .when(menu_trigger, |button| {
                // The menu's click-outside closes it on this press; the
                // click must not reopen it.
                button.on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, _, _| this.part_menu.note_trigger_press()),
                )
            })
            .on_click(cx.listener(move |this, _, window, cx| this.act(action.clone(), window, cx)))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.act(key_action.clone(), window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .children(glyph_icon)
            .child(if menu_trigger {
                // A long part name truncates instead of pushing the count out.
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .child(caption)
                    .into_any_element()
            } else {
                caption.into_any_element()
            })
            .children(count.map(|count| count_chip(&t, count)))
            .when(menu_trigger, |button| {
                button.flex_1().min_w(px(0.0)).child(icon(
                    IconName::ChevronDown,
                    12.0,
                    t.colors.text_muted(),
                ))
            })
            .when_some(
                disclosure.filter(|(_, single)| !single),
                |button, (open, _)| {
                    button.w_full().child(div().flex_1()).child(icon(
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                        12.0,
                        t.colors.text_muted(),
                    ))
                },
            )
            .into_any_element()
    }
    fn index(&mut self, compact: bool, viewport: f32, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let searching = self.searching();
        let count = if searching {
            self.hits.len()
        } else {
            self.rows.len()
        };
        let filter = self.filter_chip(
            "decision-filter".into(),
            if searching {
                text::filter_all_searching().into()
            } else if self.part.is_some() {
                text::filter_part().into()
            } else if self.all_statuses {
                text::filter_all().into()
            } else {
                text::filter_confirmed().into()
            },
            Action::Filter,
            self.all_statuses && self.part.is_none(),
            IconName::Filter,
            cx,
        );
        let part_filter = self.part_filter(cx);
        // The lines of the index as keys; a month heading starts wherever the
        // month of the row changes (compared on the date's year and month,
        // without building the label).
        let mut items: Vec<IndexItem> = Vec::new();
        if searching {
            items.extend((0..self.hits.len()).map(IndexItem::Hit));
        } else {
            let mut month = "";
            for (position, row) in self.rows.iter().enumerate() {
                let key = row.confirmed_at.get(..7).unwrap_or("");
                if key != month || position == 0 {
                    month = key;
                    items.push(IndexItem::Month(position));
                }
                items.push(IndexItem::Row(position));
            }
        }
        if self.cursor.is_some() && !searching {
            items.push(IndexItem::More);
        }
        if self.busy && count == 0 {
            items.push(IndexItem::Skeleton);
        }
        if self.loaded && count == 0 {
            items.push(IndexItem::Empty);
        }
        let list_need = index_estimate(&items);
        if items != self.index_items {
            let old = self.index_items.len();
            self.index_list.splice(0..old, items.len());
            self.index_items = items;
        }
        let rows = list(
            self.index_list.clone(),
            cx.processor(|this, ix: usize, _, cx| this.index_item(ix, cx)),
        )
        .size_full();
        // The list keeps the room its rows need; the garden gets only what is
        // left, and goes away when that is not a whole garden: the list has
        // priority and the art is never cut (`spec-lote2.md` §3.2).
        let garden_rows = garden_rows_for(viewport, list_need);
        let garden = if garden_shown(viewport, list_need) && !compact && !self.rows.is_empty() {
            self.garden()
        } else {
            None
        };
        div()
            .w(px(if compact { 248.0 } else { 296.0 }))
            .flex_none()
            .h_full()
            .flex()
            .flex_col()
            .bg(t.colors.pane())
            .border_r_1()
            .border_color(t.colors.hairline_divider())
            .child(
                div()
                    .px(px(SpacingScale::S4))
                    .pt(px(SpacingScale::S3))
                    .pb(px(SpacingScale::S2))
                    .flex()
                    .flex_col()
                    .gap(px(SpacingScale::S3))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(SpacingScale::S2))
                            .child(panel_title(&t, text::index_title()))
                            .child(count_chip(&t, count.to_string())),
                    )
                    .when(self.editor.is_none() && self.preview.is_none(), |header| {
                        // The two filters read as chips above the search,
                        // not as items of the index (`spec-lote2.md` §5).
                        header
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(px(SpacingScale::S1))
                                    .child(filter)
                                    .children(part_filter),
                            )
                            .child(self.search.clone())
                    })
                    .when(self.editor.is_some() || self.preview.is_some(), |header| {
                        header.child(
                            text_style(div(), TypeScale::BODY_SMALL)
                                .text_color(t.colors.text_muted())
                                .child(text::index_locked()),
                        )
                    }),
            )
            .child(
                div()
                    .id("decision-index-list")
                    .relative()
                    .flex_1()
                    .min_h(px(0.0))
                    .when(garden.is_some(), |list| list.max_h(px(list_need)))
                    .child(rows)
                    .child(scroll_thumb(&t, &self.index_list, &self.index_scroll)),
            )
            .children(garden.map(|garden| {
                let scene =
                    scene_canvas(Rc::new(garden), scene_time(cx.entity_id(), cx)).size_full();
                div()
                    .flex_none()
                    .h(px(garden_rows * crate::ui::scene::CELL_HEIGHT))
                    .flex()
                    .flex_col()
                    .child(scene)
            }))
            .child(
                text_style(div(), TypeScale::META)
                    .flex_none()
                    .px(px(SpacingScale::S4))
                    .py(px(SpacingScale::S2))
                    .border_t_1()
                    .border_color(t.colors.hairline_divider())
                    .text_color(t.colors.text_muted())
                    .child(if self.busy {
                        text::loading().into()
                    } else if searching {
                        text::results_summary(count)
                    } else if let Some(part) = self.active_part() {
                        text::part_summary(count, part.decisions, &part.name)
                    } else {
                        text::loaded_summary(count)
                    }),
            )
            .into_any_element()
    }
    /// Whether the search text narrows the index.
    fn searching(&self) -> bool {
        !self.query.trim().is_empty()
    }

    /// Whether a context section holds a single item: it shows open and
    /// without a chevron (`spec-lote2.md` §5).
    fn context_single(&self, index: usize) -> bool {
        self.detail
            .as_ref()
            .is_some_and(|detail| context_sections(detail)[index].1.len() == 1)
    }

    /// The garden of the index: the confirmed decisions, newest first, with
    /// the open one lit (`spec-lote2.md` §4.4).
    fn garden(&self) -> Option<Garden> {
        let mut rows: Vec<&DecisionSummary> = self
            .rows
            .iter()
            .filter(|row| row.status == DecisionStatus::Accepted)
            .collect();
        if rows.is_empty() {
            return None;
        }
        rows.sort_by(|a, b| b.confirmed_at.cmp(&a.confirmed_at));
        Some(Garden::new(
            rows.into_iter()
                .map(|row| Lantern {
                    version: row.version,
                    open: self.selected.as_deref() == Some(row.decision_id.as_str()),
                })
                .collect(),
        ))
    }

    /// A filter chip of the index: 24 px high over a light glass fill, so the
    /// filters read as chips and not as items of the list (`§5`).
    fn filter_chip(
        &mut self,
        id: String,
        label: String,
        action: Action,
        selected: bool,
        glyph: IconName,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Theme::current(cx);
        let focus = self
            .focus
            .entry(id.clone())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let key_action = action.clone();
        let menu = matches!(action, Action::PartMenu);
        let foreground = if selected {
            t.colors.text_primary()
        } else {
            t.colors.text_secondary()
        };
        let fill = if selected {
            t.colors.selection()
        } else {
            t.colors.glass_fill_low()
        };
        text_style(div(), TypeScale::META)
            .id(id)
            .h(px(24.0))
            .max_w(px(184.0))
            .px(px(SpacingScale::S2))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.0))
            .rounded(t.radius.control())
            .bg(fill)
            .hover(move |style| style.bg(t.colors.glass_fill_medium()))
            .text_color(foreground)
            .role(Role::Button)
            .aria_label(label.clone())
            .aria_selected(selected)
            .focus_visible(focus_ring(&t))
            .cursor_pointer()
            .track_focus(&focus)
            .on_click(cx.listener(move |this, _, window, cx| this.act(action.clone(), window, cx)))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.act(key_action.clone(), window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(icon(glyph, 12.0, foreground))
            .child(div().flex_1().min_w(px(0.0)).truncate().child(label))
            .when(menu, |chip| {
                chip.child(icon(IconName::ChevronDown, 12.0, t.colors.text_muted()))
            })
            .into_any_element()
    }

    /// The filter by part: a chip ("Todas as partes", or the chosen part with
    /// its count), the clear control while a part is chosen, and the menu
    /// under them. Hidden until the parts are read.
    fn part_filter(&mut self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let parts = self.parts.clone()?;
        let t = Theme::current(cx);
        let active = self.active_part().cloned();
        let label = match &active {
            Some(part) => format!("{} · {}", part.name, part.decisions),
            None => text::all_parts().to_owned(),
        };
        let trigger = self.filter_chip(
            "decision-part".into(),
            label,
            Action::PartMenu,
            active.is_some(),
            IconName::Component,
            cx,
        );
        let clear = active.as_ref().map(|part| {
            let focus = self
                .focus
                .entry("decision-part-clear".into())
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            icon_action(
                &t,
                "decision-part-clear",
                &text::clear_part_aria(&part.name),
            )
            .track_focus(&focus)
            .tooltip(tooltip(text::show_all_parts(), Some("Esc")))
            .on_click(cx.listener(|this, _, window, cx| this.act(Action::Part(None), window, cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    this.act(Action::Part(None), window, cx);
                    cx.stop_propagation();
                }
            }))
            .child(icon(IconName::Close, 14.0, t.colors.text_muted()))
        });
        let menu = self.part_menu_view(&parts, &t, cx);
        Some(
            div()
                .relative()
                .flex()
                .items_center()
                .gap(px(SpacingScale::S1))
                .child(trigger)
                .children(clear)
                .children(menu)
                .into_any_element(),
        )
    }

    /// The menu of parts: "Todas as partes" and each part with its count.
    fn part_menu_view(
        &mut self,
        parts: &DecisionParts,
        t: &Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        self.part_menu.get()?;
        let exit = self.part_menu.exit_progress();
        let options: Vec<(Option<String>, String, Option<usize>)> =
            std::iter::once((None, text::all_parts().to_owned(), None))
                .chain(parts.parts.iter().map(|part| {
                    (
                        Some(part.entity_id.clone()),
                        part.name.clone(),
                        Some(part.decisions),
                    )
                }))
                .collect();
        let keys: Vec<String> = options
            .iter()
            .map(|(id, _, _)| part_focus_key(id.as_deref()))
            .collect();
        let mut menu = menu_panel(t, "decision-part-menu", text::parts_menu_label())
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.close_part_menu(cx);
                cx.notify();
            }));
        for (index, (id, name, count)) in options.into_iter().enumerate() {
            let focus = self
                .focus
                .entry(keys[index].clone())
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            let selected = self.part == id;
            let glyph = if id.is_some() {
                IconName::Component
            } else {
                IconName::Layers
            };
            let click = id.clone();
            let keys = keys.clone();
            menu = menu.child(
                menu_item(
                    t,
                    ("decision-part-option", index),
                    glyph,
                    &name,
                    count,
                    selected,
                )
                .track_focus(&focus)
                .on_click(cx.listener(move |this, _, window, cx| {
                    if this.part_menu.is_open() {
                        this.act(Action::Part(click.clone()), window, cx);
                    }
                }))
                .on_key_down(cx.listener(
                    move |this, event: &gpui::KeyDownEvent, window, cx| {
                        let step = match event.keystroke.key.as_str() {
                            "enter" | "space" => {
                                this.act(Action::Part(id.clone()), window, cx);
                                cx.stop_propagation();
                                return;
                            }
                            "down" => 1,
                            "up" => -1,
                            _ => return,
                        };
                        let next = (index as isize + step).rem_euclid(keys.len() as isize);
                        if let Some(focus) = this.focus.get(&keys[next as usize]) {
                            window.focus(focus, cx);
                        }
                        cx.stop_propagation();
                    },
                )),
            );
        }
        if parts.parts.is_empty() {
            menu = menu.child(
                text_style(div(), TypeScale::META)
                    .px(px(SpacingScale::S2))
                    .py(px(SpacingScale::S2))
                    .text_color(t.colors.text_muted())
                    .child(text::no_parts_hint()),
            );
        }
        let menu = div().child(menu);
        let menu = match exit {
            None => menu_in("decision-part-menu-in", -4.0, menu).into_any_element(),
            Some(progress) => {
                menu_out("decision-part-menu-out", -4.0, progress, menu).into_any_element()
            }
        };
        Some(
            deferred(
                div()
                    .absolute()
                    .top(px(24.0 + SpacingScale::S1))
                    .left_0()
                    .right_0()
                    .min_w(px(240.0))
                    .child(menu),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    /// One line of the index, built when the virtual list asks for it.
    fn index_item(&mut self, ix: usize, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let Some(&item) = self.index_items.get(ix) else {
            return div().into_any_element();
        };
        match item {
            IndexItem::Month(position) => {
                let month = self
                    .rows
                    .get(position)
                    .map(|row| month_label(&row.confirmed_at))
                    .unwrap_or_default();
                section_label(&t, &month)
                    .px(px(SpacingScale::S4))
                    .pt(px(SpacingScale::S4))
                    .pb(px(SpacingScale::S2))
                    .into_any_element()
            }
            IndexItem::Row(position) => {
                let Some(row) = self.rows.get(position) else {
                    return div().into_any_element();
                };
                let entry = IndexEntry {
                    id: row.decision_id.clone(),
                    question: row.question.clone(),
                    meta: relative(&row.confirmed_at),
                    version: Some(row.version),
                    status: Some(row.status),
                };
                div()
                    .w_full()
                    .child(self.index_entry(entry, &t, cx))
                    .into_any_element()
            }
            IndexItem::Hit(position) => {
                let Some(hit) = self.hits.get(position) else {
                    return div().into_any_element();
                };
                let entry = IndexEntry {
                    id: hit.decision_id.clone(),
                    question: hit.question.clone(),
                    meta: hit.snippet.replace(['[', ']'], ""),
                    version: None,
                    status: None,
                };
                div()
                    .w_full()
                    .child(self.index_entry(entry, &t, cx))
                    .into_any_element()
            }
            IndexItem::More => self
                .button(
                    "more-decisions".into(),
                    text::load_more().into(),
                    Action::More,
                    false,
                    cx,
                )
                .into_any_element(),
            IndexItem::Skeleton => skeleton_list(&t, "decision-skeleton", 4),
            IndexItem::Empty => text_style(div(), TypeScale::BODY_SMALL)
                .p(px(SpacingScale::S3))
                .text_color(t.colors.text_muted())
                .child(match (!self.searching(), self.active_part()) {
                    (true, Some(part)) => text::empty_index_part(&part.name),
                    (true, None) => text::empty_index().to_owned(),
                    (false, Some(part)) => text::empty_search_part(&part.name),
                    (false, None) => text::empty_search().to_owned(),
                })
                .into_any_element(),
        }
    }

    /// A decision (or search hit) of the index.
    fn index_entry(&mut self, entry: IndexEntry, t: &Theme, cx: &mut Context<Self>) -> AnyElement {
        let IndexEntry {
            id,
            question,
            meta,
            version,
            status,
        } = entry;
        let active = self.selected.as_deref() == Some(&id);
        let focus = self
            .focus
            .entry(format!("row-{id}"))
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let key_id = id.clone();
        let hovered = self.hovered.as_deref() == Some(id.as_str());
        let hover_key = id.clone();
        let hover_id = gpui::ElementId::Name(format!("decision-hover-{id}").into());
        let row = div()
            .id(format!("decision-{id}"))
            .relative()
            .px(px(SpacingScale::S4))
            .py(px(SpacingScale::S3))
            .flex()
            .flex_col()
            .gap(px(SpacingScale::S1))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if track_hover(&mut this.hovered, hover_key.clone(), *hovered) {
                    cx.notify();
                }
            }))
            .role(Role::Button)
            .aria_label(question.clone())
            .aria_selected(active)
            .track_focus(&focus)
            .focus_visible(focus_ring(t))
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, window, cx| {
                this.act(Action::Select(id.clone()), window, cx)
            }))
            .on_key_down(
                cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        this.act(Action::Select(key_id.clone()), window, cx);
                        cx.stop_propagation();
                    }
                }),
            );
        let row = mark_selected(row, t, active)
            // Date and version lead; the state only appears when it
            // differs from the confirmed default the index is filtered to.
            .children(status.map(|status| {
                div()
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S2))
                    .child(
                        text_style(div(), TypeScale::META)
                            .text_color(t.colors.text_muted())
                            .child(meta.clone()),
                    )
                    .child(div().flex_1())
                    .when(status != DecisionStatus::Accepted, |line| {
                        line.child(status_pill(t, t.colors.text_muted(), text::superseded()))
                    })
                    .children(version.map(|version| count_chip(t, format!("v{version}"))))
            }))
            .child(
                word_wrapped(&question, TypeScale::ROW_TITLE, Some(2))
                    .text_color(t.colors.text_primary()),
            )
            .when(status.is_none(), |row| {
                row.child(
                    text_style(div(), TypeScale::META)
                        .text_color(t.colors.text_muted())
                        .child(meta),
                )
            });
        hover_tint(row, hover_id, hovered, !active, t).into_any_element()
    }

    fn document(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let Some(mut detail) = self.detail.clone() else {
            if self.busy || !self.loaded {
                return div().into_any_element();
            }
            if let Some(name) = self.active_part().map(|part| part.name.clone()) {
                let searching = self.searching();
                let clear = self.button(
                    "part-empty-clear".into(),
                    text::show_all_parts().into(),
                    Action::Part(None),
                    false,
                    cx,
                );
                let (title, body) = if searching {
                    (
                        text::part_search_empty_title(&name),
                        text::part_search_empty_body(&name),
                    )
                } else {
                    (text::part_empty_title(&name), text::part_empty_body(&name))
                };
                return empty_panel(&t, IconName::Component, text::part_kicker(), &title, &body)
                    .min_h(px(420.0))
                    .child(div().pt(px(SpacingScale::S2)).child(clear))
                    .into_any_element();
            }
            return if !self.searching() {
                crate::ui::patterns::empty_panel_mascot(
                    &t,
                    crate::screens::assistant::portrait(),
                    text::empty_kicker(),
                    text::empty_title(),
                    text::empty_body(),
                )
            } else {
                empty_panel(
                    &t,
                    IconName::Search,
                    text::search_kicker(),
                    text::search_empty_title(),
                    text::search_empty_body(),
                )
            }
            .min_h(px(420.0))
            .into_any_element();
        };
        if self.history {
            let back = self.button(
                "document-back".into(),
                text::back_to_document().into(),
                Action::Document,
                false,
                cx,
            );
            let mut history = div()
                .w_full()
                .max_w(px(READING_WIDTH))
                .mx_auto()
                .flex()
                .flex_col()
                .gap(px(SpacingScale::S4))
                .child(div().flex().child(back))
                .child(text_style(div(), TypeScale::HEADING_1).child(text::history_title()))
                .child(
                    text_style(div(), TypeScale::BODY_SMALL)
                        .text_color(t.colors.text_muted())
                        .child(text::history_hint()),
                );
            for revision in &detail.revisions {
                history = history.child(
                    div()
                        .p(px(SpacingScale::S4))
                        .border_1()
                        .border_color(t.colors.hairline_divider())
                        .rounded(t.radius.surface())
                        .child(self.button(
                            format!("version-{}", revision.version),
                            if revision.version == detail.summary.version {
                                text::version_line_current(
                                    revision.version,
                                    &short_date(&revision.created_at),
                                )
                            } else {
                                format!(
                                    "v{} · {}",
                                    revision.version,
                                    short_date(&revision.created_at)
                                )
                            },
                            Action::Version(revision.version),
                            false,
                            cx,
                        ))
                        .child(
                            text_style(div(), TypeScale::HEADING_3)
                                .mt(px(SpacingScale::S3))
                                .child(revision.question.clone()),
                        )
                        .child(
                            text_style(div(), TypeScale::BODY_SMALL)
                                .mt(px(SpacingScale::S2))
                                .text_color(t.colors.text_muted())
                                .child(revision.choice.clone()),
                        ),
                );
            }
            return history.into_any_element();
        }
        if let Some(version) = self.version {
            if let Some(revision) = detail
                .revisions
                .iter()
                .find(|revision| revision.version == version)
            {
                detail.summary.question = revision.question.clone();
                detail.summary.choice = revision.choice.clone();
                detail.rationale = revision.rationale.clone();
                detail.assumptions = revision.assumptions.clone();
                detail.scope = revision.scope.clone();
                detail.qualifiers = revision.qualifiers.clone();
                detail.consequences = revision.consequences.clone();
                detail.reconsider_when = revision.reconsider_when.clone();
                detail.summary.version = revision.version;
                detail.summary.updated_at = revision.created_at.clone();
            }
        }
        let current = self.version.is_none();
        let revisions = detail.revisions.len();
        let history_link = self.button(
            "history-open".into(),
            text::history_label(revisions),
            Action::History,
            false,
            cx,
        );
        let actions: Vec<AnyElement> = if current {
            vec![
                self.button(
                    "export-open".into(),
                    text::export_open().into(),
                    Action::Export(ExportFormat::Markdown),
                    false,
                    cx,
                ),
                self.button(
                    "revise-open".into(),
                    text::revise().into(),
                    Action::Revise,
                    true,
                    cx,
                ),
            ]
        } else {
            vec![self.button(
                "current-version".into(),
                text::back_to_current().into(),
                Action::Document,
                false,
                cx,
            )]
        };
        let badge = if detail.summary.status == DecisionStatus::Accepted {
            status_pill(&t, t.colors.status_success(), text::confirmed_badge())
        } else {
            status_pill(&t, t.colors.text_muted(), text::superseded())
        };
        let mut document = div()
            .w_full()
            .max_w(px(READING_WIDTH))
            .mx_auto()
            .flex()
            .flex_col()
            .gap(px(SpacingScale::S6))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(SpacingScale::S2))
                    .child(badge)
                    .child(
                        text_style(div(), TypeScale::META)
                            .text_color(t.colors.text_muted())
                            .child(format!(
                                "v{} · {}",
                                detail.summary.version,
                                short_date(&detail.summary.updated_at)
                            )),
                    )
                    .child(history_link)
                    .child(div().flex_1())
                    .children(actions),
            )
            .when(!current, |view| {
                view.child(
                    text_style(div(), TypeScale::BODY_SMALL)
                        .px(px(SpacingScale::S3))
                        .py(px(SpacingScale::S2))
                        .rounded(t.radius.control())
                        .bg(t.colors.selection())
                        .child(text::historical_note()),
                )
            })
            .child(reading_title(&detail.summary.question))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(SpacingScale::S2))
                    .border_l_2()
                    .border_color(t.colors.accent_hover())
                    .pl(px(SpacingScale::S4))
                    .child(
                        section_label(&t, text::confirmed_choice())
                            .text_color(t.colors.accent_hover()),
                    )
                    .child(
                        text_style(div(), TypeScale::HEADING_2)
                            .child(detail.summary.choice.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(SpacingScale::S2))
                    .child(section_label(&t, text::label_rationale()))
                    .child(
                        text_style(div(), TypeScale::BODY)
                            .text_color(t.colors.text_secondary())
                            .child(detail.rationale.clone()),
                    ),
            );
        document = document.child(super::review_editor::qualifier_reading(
            &t,
            &detail.qualifiers,
        ));
        // One disclosure per row: opening one never reflows the others.
        let mut context = div()
            .flex()
            .flex_col()
            .gap(px(2.0))
            .border_t_1()
            .border_color(t.colors.hairline_divider())
            .pt(px(SpacingScale::S5));
        for (index, (label, items)) in context_sections(&detail).into_iter().enumerate() {
            let single = self.context_single(index);
            let mut section = div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(SpacingScale::S1))
                .child(self.button(
                    format!("context-{index}"),
                    format!("{label} · {}", items.len()),
                    Action::Context(index),
                    false,
                    cx,
                ));
            if single || self.contexts[index] {
                if items.is_empty() {
                    section = section.child(
                        text_style(div(), TypeScale::BODY_SMALL)
                            .pl(px(SpacingScale::S8))
                            .pb(px(SpacingScale::S2))
                            .text_color(t.colors.text_muted())
                            .child(text::no_items()),
                    );
                } else {
                    section = section.children(items.iter().map(|item| {
                        text_style(div(), TypeScale::BODY_SMALL)
                            .pl(px(SpacingScale::S8))
                            .text_color(t.colors.text_secondary())
                            .child(format!("• {item}"))
                    }));
                    section = section.child(div().h(px(SpacingScale::S2)));
                }
            }
            context = context.child(section);
        }
        document = document
            .child(
                div()
                    .border_t_1()
                    .border_color(t.colors.hairline_divider())
                    .pt(px(SpacingScale::S4))
                    .flex()
                    .flex_col()
                    .gap(px(SpacingScale::S3))
                    .child(section_header(&t, text::context_title()))
                    .child(context.border_t_0().pt(px(0.0))),
            )
            .child(self.evidence(cx))
            .child(self.relations_section(cx));
        document = document.child(
            div()
                .border_t_1()
                .border_color(t.colors.hairline_divider())
                .pt(px(SpacingScale::S4))
                .flex()
                .flex_col()
                .gap(px(SpacingScale::S1))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(SpacingScale::S2))
                        .child(section_label(&t, text::origin())),
                )
                .child(
                    text_style(div(), TypeScale::META)
                        .text_color(t.colors.text_secondary())
                        .child(if detail.provenance.capture_id.is_some() {
                            text::origin_captured()
                        } else {
                            text::origin_uncaptured()
                        }),
                )
                .child(
                    text_style(div(), TypeScale::META)
                        .text_color(t.colors.text_muted())
                        .child(detail.provenance.project_location.clone()),
                ),
        );
        document.into_any_element()
    }
    fn relations_section(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let colors = t.colors;
        let accepted = self
            .detail
            .as_ref()
            .is_some_and(|detail| detail.summary.status == DecisionStatus::Accepted);
        let links = self.links.clone().unwrap_or_default();
        let open = (accepted && self.relating.is_none()).then(|| {
            self.button(
                "relate-open".into(),
                text::relate().into(),
                Action::Relate(Some(RelationKind::DependsOn)),
                false,
                cx,
            )
        });
        let header = section_header(&t, text::relations())
            .when(!links.is_empty(), |row| {
                row.child(count_chip(&t, links.len().to_string()))
            })
            .children(open);
        let mut panel = div()
            .border_t_1()
            .border_color(colors.hairline_divider())
            .pt(px(SpacingScale::S4))
            .flex()
            .flex_col()
            .gap(px(SpacingScale::S2))
            .child(header);
        if links.is_empty() && self.relating.is_none() {
            panel = panel.child(
                text_style(div(), TypeScale::BODY_SMALL)
                    .text_color(colors.text_muted())
                    .child(if accepted {
                        text::no_relations_accepted()
                    } else {
                        text::no_relations()
                    }),
            );
        }
        let rows: Vec<AnyElement> = links
            .iter()
            .enumerate()
            .map(|(index, link)| {
                let target = link.other_id.clone();
                div()
                    .id(("relation", index))
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S3))
                    .px(px(SpacingScale::S3))
                    .py(px(SpacingScale::S2))
                    .rounded(t.radius.control())
                    .border_1()
                    .border_color(colors.hairline_divider())
                    .cursor_pointer()
                    .hover(move |style| style.bg(colors.glass_fill_medium()))
                    .active(move |style| style.bg(colors.glass_fill_strong()))
                    .role(Role::Button)
                    .aria_label(format!(
                        "{}: {}",
                        relation_label(link.kind, link.direction),
                        link.question
                    ))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.act(Action::Select(target.clone()), window, cx)
                    }))
                    .child(
                        text_style(div(), TypeScale::META)
                            .w(px(112.0))
                            .flex_none()
                            .text_color(relation_color(&t, link.kind))
                            .child(relation_label(link.kind, link.direction)),
                    )
                    .child(
                        text_style(div(), TypeScale::BODY_SMALL)
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .child(link.question.clone()),
                    )
                    .when(link.superseded, |row| {
                        row.child(status_pill(&t, colors.text_muted(), text::superseded()))
                    })
                    .child(icon(IconName::ChevronRight, 14.0, colors.text_muted()))
                    .into_any_element()
            })
            .collect();
        panel = panel.children(rows);
        if let Some(kind) = self.relating {
            let picker = self.relation_picker(kind, &links, cx);
            panel = panel.child(picker);
        }
        panel.into_any_element()
    }
    fn relation_picker(
        &mut self,
        kind: RelationKind,
        links: &[LinkItem],
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = Theme::current(cx);
        let colors = t.colors;
        let current = self.selected.clone().unwrap_or_default();
        let candidates: Vec<(String, String)> = self
            .rows
            .iter()
            .filter(|row| {
                row.decision_id != current
                    && row.status == DecisionStatus::Accepted
                    && !links
                        .iter()
                        .any(|link| link.other_id == row.decision_id && link.kind == kind)
            })
            .map(|row| (row.decision_id.clone(), row.question.clone()))
            .collect();
        let hint = match kind {
            RelationKind::DependsOn => text::hint_depends(),
            RelationKind::ConflictsWith => text::hint_conflicts(),
            RelationKind::Supersedes => text::hint_supersedes(),
        };
        let mut chips: Vec<AnyElement> = Vec::new();
        for (option, id, label) in [
            (
                RelationKind::DependsOn,
                "relate-kind-depends",
                text::rel_depends_on(),
            ),
            (
                RelationKind::ConflictsWith,
                "relate-kind-conflicts",
                text::rel_conflicts(),
            ),
            (
                RelationKind::Supersedes,
                "relate-kind-supersedes",
                text::rel_supersedes(),
            ),
        ] {
            chips.push(self.button(
                id.into(),
                label.into(),
                Action::Relate(Some(option)),
                option == kind,
                cx,
            ));
        }
        let cancel = self.button(
            "relate-cancel".into(),
            text::cancel().into(),
            Action::Relate(None),
            false,
            cx,
        );
        let list = if candidates.is_empty() {
            text_style(div(), TypeScale::BODY_SMALL)
                .text_color(colors.text_secondary())
                .child(text::no_candidates())
                .into_any_element()
        } else {
            div()
                .id("relate-candidates")
                .max_h(px(240.0))
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .role(Role::List)
                .children(
                    candidates
                        .into_iter()
                        .enumerate()
                        .map(|(index, (id, question))| {
                            div()
                                .id(("relate-candidate", index))
                                .flex()
                                .items_center()
                                .gap(px(SpacingScale::S2))
                                .px(px(SpacingScale::S2))
                                .py(px(SpacingScale::S2))
                                .rounded(t.radius.control())
                                .cursor_pointer()
                                .hover(move |style| style.bg(colors.glass_fill_medium()))
                                .active(move |style| style.bg(colors.glass_fill_strong()))
                                .role(Role::Button)
                                .aria_label(text::relate_with_aria(&question))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.act(Action::Link(id.clone()), window, cx)
                                }))
                                .child(icon(IconName::Decision, 14.0, colors.text_muted()))
                                .child(
                                    text_style(div(), TypeScale::BODY_SMALL)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .truncate()
                                        .child(question),
                                )
                        }),
                )
                .into_any_element()
        };
        div()
            .p(px(SpacingScale::S3))
            .flex()
            .flex_col()
            .gap(px(SpacingScale::S3))
            .rounded(t.radius.surface())
            .border_1()
            .border_color(if kind == RelationKind::Supersedes {
                colors.status_warning()
            } else {
                colors.glass_border_card()
            })
            .bg(colors.glass_fill_card())
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(SpacingScale::S1))
                    .id("relate-kinds")
                    .role(Role::RadioGroup)
                    .aria_label(text::relation_kind_aria())
                    .children(chips)
                    .child(div().flex_1())
                    .child(cancel),
            )
            .child(
                text_style(div(), TypeScale::META)
                    .text_color(colors.text_muted())
                    .child(hint),
            )
            .child(list)
            .into_any_element()
    }
    fn evidence(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let header = section_header(&t, text::evidences())
            .child(count_chip(&t, text::sources_count(self.sources.len())));
        let panel = div()
            .flex()
            .flex_col()
            .gap(px(SpacingScale::S3))
            .child(header);
        if self.sources.is_empty() {
            return panel
                .child(
                    text_style(div(), TypeScale::BODY_SMALL)
                        .text_color(t.colors.text_muted())
                        .child(text::no_sources()),
                )
                .into_any_element();
        }
        let mut tabs = evidence::tab_strip(&t, "decision-source-tabs");
        for index in 0..self.sources.len() {
            let focus = self
                .focus
                .entry(format!("source-{index}"))
                .or_insert_with(|| cx.focus_handle().tab_stop(true))
                .clone();
            let tab = match &self.sources[index].artifact {
                Some(artifact) => evidence::tab(
                    &t,
                    ("decision-source", index),
                    artifact,
                    self.source == index,
                ),
                None => evidence::tab(
                    &t,
                    ("decision-source", index),
                    &application::inbox::ArtifactView {
                        artifact_id: self.sources[index].link.artifact_id.clone(),
                        kind: String::new(),
                        content: String::new(),
                        metadata: String::new(),
                    },
                    self.source == index,
                ),
            };
            tabs = tabs.child(
                tab.track_focus(&focus)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.act(Action::Source(index), window, cx)
                    }))
                    .on_key_down(cx.listener(
                        move |this, event: &gpui::KeyDownEvent, window, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                this.act(Action::Source(index), window, cx);
                                cx.stop_propagation();
                            }
                        },
                    )),
            );
        }
        let mut frame = evidence::frame(&t).child(tabs);
        let artifact = self
            .sources
            .get(self.source)
            .and_then(|source| source.artifact.clone());
        let copy = self.button(
            "copy-source".into(),
            text::copy_excerpt().into(),
            Action::CopySource,
            false,
            cx,
        );
        let expand = self.button(
            "expand-source".into(),
            if self.expanded {
                text::collapse().into()
            } else {
                text::expand_reading().into()
            },
            Action::ExpandSource,
            self.expanded,
            cx,
        );
        let lines = self.lines.get(self.source).and_then(Option::as_ref);
        match (artifact, lines) {
            (Some(artifact), Some(lines)) => {
                let caption = evidence::caption_row(&t, &artifact, lines)
                    .child(copy)
                    .child(expand);
                frame = frame.child(caption).child(evidence::body(
                    &artifact,
                    format!(
                        "decision-code-{}-{}",
                        self.selected.as_deref().unwrap_or(""),
                        self.source
                    ),
                    lines,
                    if self.expanded { 480.0 } else { 280.0 },
                    t,
                ));
            }
            _ => {
                frame = frame.child(
                    text_style(div(), TypeScale::BODY_SMALL)
                        .p(px(SpacingScale::S5))
                        .text_color(t.colors.text_muted())
                        .child(text::source_unavailable()),
                );
            }
        }
        panel.child(frame).into_any_element()
    }
    fn export_preview(&mut self, max_height: f32, cx: &mut Context<Self>) -> AnyElement {
        let t = Theme::current(cx);
        let document = self.preview.clone().expect("preview mounted");
        let json = document.format == ExportFormat::Json;
        let mut panel = div().size_full().flex().flex_col().child(
            div()
                .h(px(48.0))
                .flex_none()
                .px(px(SpacingScale::S4))
                .flex()
                .items_center()
                .gap(px(SpacingScale::S1))
                .border_b_1()
                .border_color(t.colors.hairline_divider())
                .child(
                    text_style(div(), TypeScale::HEADING_3)
                        .flex_1()
                        .child(text::export_preview_title()),
                )
                .child(self.button(
                    "export-close".into(),
                    text::cancel().into(),
                    Action::CloseExport,
                    false,
                    cx,
                ))
                .child(self.button(
                    "export-md".into(),
                    "Markdown".into(),
                    Action::Export(ExportFormat::Markdown),
                    !json,
                    cx,
                ))
                .child(self.button(
                    "export-json".into(),
                    "JSON".into(),
                    Action::Export(ExportFormat::Json),
                    json,
                    cx,
                )),
        );
        panel = panel.child(
            div()
                .px(px(SpacingScale::S6))
                .py(px(SpacingScale::S3))
                .flex()
                .items_center()
                .gap(px(SpacingScale::S3))
                .child(
                    text_style(div(), TypeScale::META)
                        .flex_1()
                        .text_color(t.colors.text_muted())
                        .child(text::export_size(document.bytes)),
                )
                .child(self.button(
                    "export-save".into(),
                    text::choose_destination().into(),
                    Action::SaveExport(false),
                    true,
                    cx,
                )),
        );
        if let Some(path) = &self.overwrite {
            panel = panel.child(
                div()
                    .p(px(SpacingScale::S4))
                    .bg(t.colors.selection())
                    .child(
                        text_style(div(), TypeScale::BODY_SMALL)
                            .mb(px(SpacingScale::S2))
                            .child(text::overwrite_prompt(&path.display().to_string())),
                    )
                    .child(self.button(
                        "export-overwrite".into(),
                        text::overwrite_button().into(),
                        Action::SaveExport(true),
                        true,
                        cx,
                    )),
            );
        }
        let source = application::inbox::ArtifactView {
            artifact_id: "export".into(),
            kind: "export_document".into(),
            content: document.content,
            metadata: format!(
                "{{\"file\":\"{}.{}\"}}",
                text::export_file_prefix(),
                if json { "json" } else { "md" }
            ),
        };
        let lines = SourceLines::new(&source);
        panel
            .child(
                div().flex_1().min_h(px(0.0)).p(px(SpacingScale::S6)).child(
                    evidence::frame(&t)
                        .child(evidence::caption_row(&t, &source, &lines))
                        .child(evidence::body(
                            &source,
                            "export-preview-content".into(),
                            &lines,
                            max_height,
                            t,
                        )),
                ),
            )
            .into_any_element()
    }
}
impl<S: DecisionsStores + Send + 'static> Render for DecisionsScreen<S> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let _probe = crate::ui::perf::Probe::start("decisions");
        if self.restore_focus {
            self.restore_focus = false;
            window.focus(&self.reader_focus, cx);
        }
        let t = Theme::current(cx);
        let compact = window.viewport_size().width < px(1300.0);
        self.search.update(cx, |field, _| {
            field.set_width(if compact { 208.0 } else { 256.0 })
        });
        let content = if let Some(editor) = &self.editor {
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(div().flex_1().min_h(px(0.0)).child(editor.clone()))
                .child(self.evidence(cx))
                .into_any_element()
        } else if self.preview.is_some() {
            self.export_preview(
                (f32::from(window.viewport_size().height) - 450.0).max(140.0),
                cx,
            )
        } else {
            let document = self.document(cx);
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .id(format!(
                            "decision-reader-{}-{:?}-{}",
                            self.selected.as_deref().unwrap_or("empty"),
                            self.version,
                            self.history
                        ))
                        .flex_1()
                        .min_h(px(0.0))
                        .overflow_y_scroll()
                        .px(px(if compact {
                            SpacingScale::S6
                        } else {
                            SpacingScale::S8
                        }))
                        .py(px(SpacingScale::S8))
                        .child(fade_in(
                            div().child(document),
                            gpui::ElementId::Name(
                                format!(
                                    "decision-doc-{}-{:?}-{}",
                                    self.selected.as_deref().unwrap_or("empty"),
                                    self.version,
                                    self.history
                                )
                                .into(),
                            ),
                        )),
                )
                .into_any_element()
        };
        let mut reader = div().flex_1().min_w(px(0.0)).h_full().flex().flex_col();
        if let Some(error) = self.error.clone() {
            reader = reader.child(error_banner(&t, &error).when(
                self.editor.is_none() && self.preview.is_none(),
                |bar| {
                    bar.child(self.button(
                        "decisions-retry".into(),
                        text::retry().into(),
                        Action::Retry,
                        false,
                        cx,
                    ))
                },
            ));
        }
        if self.notice.is_some() && self.notice != self.notice_scheduled {
            self.notice_scheduled = self.notice.clone();
            let shown = self.notice.clone();
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(TOAST_DURATION).await;
                let _ = this.update(cx, |screen, cx| {
                    if screen.notice == shown {
                        screen.notice = None;
                        screen.notice_scheduled = None;
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        if let Some(notice) = &self.notice {
            reader = reader.relative().child(toast(&t, notice, SpacingScale::S6));
        }
        reader = reader.child(div().flex_1().min_h(px(0.0)).child(content));
        let index = self.index(compact, f32::from(window.viewport_size().height), cx);
        // Focus moves once the menu's options (or the trigger) exist.
        if let Some(into_menu) = self.part_focus.take() {
            let key = if into_menu && self.part_menu.is_open() {
                part_focus_key(self.part.as_deref())
            } else {
                "decision-part".to_owned()
            };
            if let Some(focus) = self.focus.get(&key) {
                window.focus(focus, cx);
            }
        }
        div()
            .id("decisions-screen")
            .track_focus(&self.reader_focus)
            .size_full()
            .flex()
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key != "escape" {
                    return;
                }
                if this.part_menu.is_open() {
                    this.close_part_menu(cx);
                    this.part_focus = Some(false);
                    cx.stop_propagation();
                    cx.notify();
                } else if this.part.is_some()
                    && this.relating.is_none()
                    && !this.search.read(cx).focus_handle(cx).is_focused(window)
                {
                    this.choose_part(None, cx);
                    cx.stop_propagation();
                }
            }))
            .child(index)
            .child(reader)
    }
}

/// Focus key of an option of the menu of parts.
fn part_focus_key(part: Option<&str>) -> String {
    format!("part-option-{}", part.unwrap_or("all"))
}
fn load_document<S: DecisionStore + InboxStore>(
    decisions: &Decisions<S>,
    id: &str,
    project: Option<&str>,
) -> Result<(DecisionDetail, Vec<DecisionSource>), String> {
    let detail = decisions
        .detail(id)
        .map_err(|_| text::open_failed().to_owned())?;
    if Some(detail.summary.project_id.as_str()) != project {
        return Err(text::not_in_project().into());
    }
    let sources = decisions
        .sources(&detail)
        .map_err(|_| text::sources_failed().to_owned())?;
    Ok((detail, sources))
}
fn month_label(value: &str) -> String {
    use chrono::Datelike;
    match chrono::DateTime::parse_from_rfc3339(value) {
        Ok(date) => {
            let date = date.with_timezone(&chrono::Local);
            text::month_year(date.month0(), date.year())
        }
        Err(_) => text::date_unregistered().into(),
    }
}

/// The four sections of the context accordion, in order.
fn context_sections(detail: &DecisionDetail) -> [(&'static str, &[String]); 4] {
    [
        (text::label_scope(), &detail.scope),
        (text::label_assumptions(), &detail.assumptions),
        (text::label_consequences(), &detail.consequences),
        (text::label_reconsider_when(), &detail.reconsider_when),
    ]
}

/// How a relation reads from the open decision.
fn relation_label(kind: RelationKind, direction: RelationDirection) -> &'static str {
    match (kind, direction) {
        (RelationKind::Supersedes, RelationDirection::Outgoing) => text::rel_supersedes(),
        (RelationKind::Supersedes, RelationDirection::Incoming) => text::rel_superseded_by(),
        (RelationKind::DependsOn, RelationDirection::Outgoing) => text::rel_depends_on(),
        (RelationKind::DependsOn, RelationDirection::Incoming) => text::rel_basis_of(),
        (RelationKind::ConflictsWith, _) => text::rel_conflicts(),
    }
}

fn relation_color(theme: &Theme, kind: RelationKind) -> gpui::Rgba {
    match kind {
        RelationKind::Supersedes => theme.colors.accent_hover(),
        RelationKind::DependsOn => theme.colors.status_info(),
        RelationKind::ConflictsWith => theme.colors.status_warning(),
    }
}

fn relation_notice(kind: RelationKind) -> &'static str {
    match kind {
        RelationKind::Supersedes => text::notice_superseded(),
        RelationKind::DependsOn => text::notice_depends(),
        RelationKind::ConflictsWith => text::notice_conflict(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        garden_rows_for, garden_shown, index_estimate, IndexItem, GARDEN_MIN_ROWS, GARDEN_ROWS,
        MONTH_HEIGHT, ROW_HEIGHT,
    };

    /// A short index: one month heading and three rows.
    fn short_list() -> Vec<IndexItem> {
        vec![
            IndexItem::Month(0),
            IndexItem::Row(0),
            IndexItem::Row(1),
            IndexItem::Row(2),
        ]
    }

    #[test]
    fn the_estimate_counts_rows_and_month_headings() {
        assert_eq!(
            index_estimate(&short_list()),
            3.0 * ROW_HEIGHT + MONTH_HEIGHT
        );
        assert_eq!(
            index_estimate(&[IndexItem::Month(0), IndexItem::Month(1)]),
            2.0 * MONTH_HEIGHT
        );
    }

    #[test]
    fn a_short_list_keeps_a_whole_garden() {
        let need = index_estimate(&short_list());
        assert!(garden_shown(900.0, need));
        assert_eq!(garden_rows_for(900.0, need), 25.0);
        assert_eq!(garden_rows_for(2560.0, need), GARDEN_ROWS);
    }

    #[test]
    fn a_list_that_does_not_fit_with_it_hides_the_garden() {
        // The five demo rows and the two month headings of the reference list
        // need more room than 1440x900 leaves under a whole garden.
        let need = 5.0 * ROW_HEIGHT + 2.0 * MONTH_HEIGHT;
        assert_eq!(garden_rows_for(900.0, need), 6.0);
        assert!(!garden_shown(900.0, need));
        // And a list of a full page leaves no room even on a large window.
        let long = 50.0 * ROW_HEIGHT + 12.0 * MONTH_HEIGHT;
        assert!(!garden_shown(1080.0, long));
        assert!(!garden_shown(2160.0, long));
    }

    #[test]
    fn below_the_minimum_rows_the_garden_is_absent() {
        let need = index_estimate(&short_list());
        assert!(garden_rows_for(760.0, need) < GARDEN_MIN_ROWS);
        assert!(!garden_shown(760.0, need));
        assert!(!garden_shown(800.0, need));
    }
}
