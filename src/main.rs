#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod awake;
mod diagnose;
mod icon;
mod library;
mod player;
mod theme;
mod thumbs;
mod yt;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, FontId, Frame, Id, Key, LayerId, Margin, Order, Popup,
    PopupCloseBehavior, Pos2, Rect, Response, Sense, Shadow, Stroke, StrokeKind, Ui, UiBuilder, Vec2, pos2,
    text::LayoutJob, vec2,
};
use library::{Library, Playlist};
use player::{Control, Player};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use theme::*;
use yt::{Tools, Video};

const GAP: f32 = 22.0;
const MIN_CARD_W: f32 = 270.0;
const THUMB_RADIUS: u8 = 12;
const TOAST_FOR: Duration = Duration::from_millis(2600);
const PLAYER_BAR_H: f32 = 92.0;
const RESTART_INSTEAD_OF_PREV: f64 = 3.0;
const SIDEBAR_W: f32 = 232.0;
const ROW_H: f32 = 64.0;
const CONFIRM_DELETE_FOR: Duration = Duration::from_secs(3);

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(String::as_str) == Some("--diagnose") {
        print_diagnostics(args.get(2).map(String::as_str));
        return Ok(());
    }
    std::thread::spawn(yt::warm_up);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("fast.yt")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([640.0, 460.0])
            .with_icon(Arc::new(theme::app_icon())),
        ..Default::default()
    };
    eframe::run_native(
        "fast.yt",
        options,
        Box::new(|cc| {
            cc.egui_ctx.add_bytes_loader(Arc::new(thumbs::ThumbnailLoader::default()));
            egui_extras::install_image_loaders(&cc.egui_ctx);
            theme::install(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}

enum Phase {
    Idle,
    Searching { started: Instant },
    Results { took: Duration },
    Failed(String),
}

type Inbox = Arc<Mutex<Option<(u64, Result<Vec<Video>, String>)>>>;

#[derive(Clone, Copy, PartialEq)]
enum View {
    Search,
    Playlist(usize),
}

#[derive(Debug, PartialEq)]
enum AddTarget {
    Existing(usize),
    New(String),
}

struct TrackDrag {
    playlist: usize,
    index: usize,
}

struct App {
    tools: Tools,
    query: String,
    shown_query: String,
    phase: Phase,
    videos: Vec<Video>,
    selected: Option<usize>,
    columns: usize,
    scroll_to_selected: bool,
    generation: u64,
    inbox: Inbox,
    focus_search: bool,
    toast: Option<(String, Instant)>,
    player: Player,
    queue: Vec<Video>,
    queue_pos: usize,
    now_playing: Option<Video>,
    seek_drag: Option<f64>,
    muted_from: Option<f64>,
    library: Library,
    view: View,
    queue_playlist: Option<usize>,
    list_selected: Option<usize>,
    new_playlist_name: String,
    renaming: Option<String>,
    focus_rename: bool,
    confirm_delete: Option<Instant>,
}

impl App {
    fn new() -> Self {
        let (library, load_error) = Library::open();
        Self::with_library(library, load_error)
    }

    fn with_library(library: Library, load_error: Option<String>) -> Self {
        Self {
            tools: Tools::discover(),
            query: String::new(),
            shown_query: String::new(),
            phase: Phase::Idle,
            videos: Vec::new(),
            selected: None,
            columns: 1,
            scroll_to_selected: false,
            generation: 0,
            inbox: Arc::default(),
            focus_search: true,
            toast: load_error.map(|e| (e, Instant::now())),
            player: Player::new(),
            queue: Vec::new(),
            queue_pos: 0,
            now_playing: None,
            seek_drag: None,
            muted_from: None,
            library,
            view: View::Search,
            queue_playlist: None,
            list_selected: None,
            new_playlist_name: String::new(),
            renaming: None,
            focus_rename: false,
            confirm_delete: None,
        }
    }

    fn submit(&mut self, ctx: &egui::Context) {
        let query = self.query.trim().to_owned();
        if query.is_empty() {
            return;
        }
        if let Some(link) = yt::as_direct_link(&query) {
            let video = Video { title: link.to_owned(), id: String::new(), ..Default::default() };
            let link = link.to_owned();
            self.start_audio(vec![video], 0, Some(link), ctx);
            self.queue_playlist = None;
            return;
        }
        self.generation += 1;
        let generation = self.generation;
        self.view = View::Search;
        self.shown_query = query.clone();
        self.phase = Phase::Searching { started: Instant::now() };
        let (inbox, tools, ctx) = (self.inbox.clone(), self.tools.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = yt::search(&tools, &query);
            *inbox.lock().unwrap() = Some((generation, result));
            ctx.request_repaint();
        });
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if let Some(finished_ok) = self.player.poll_finished() {
            if finished_ok && self.queue_pos + 1 < self.queue.len() {
                let (queue, next) = (std::mem::take(&mut self.queue), self.queue_pos + 1);
                self.start_audio(queue, next, None, ctx);
            } else {
                if !finished_ok {
                    self.toast("Couldn't play that one".into());
                }
                self.now_playing = None;
            }
        }

        let Some((generation, result)) = self.inbox.lock().unwrap().take() else {
            return;
        };
        if generation != self.generation {
            return;
        }
        let took = match &self.phase {
            Phase::Searching { started } => started.elapsed(),
            _ => Duration::ZERO,
        };
        match result {
            Ok(videos) => {
                self.videos = videos;
                self.selected = (!self.videos.is_empty()).then_some(0);
                self.scroll_to_selected = true;
                self.phase = Phase::Results { took };
            }
            Err(e) => self.phase = Phase::Failed(e),
        }
    }

    fn toast(&mut self, message: String) {
        self.toast = Some((message, Instant::now()));
    }

    /// Loads the song most likely to play next, so starting it is instant.
    fn prefetch(&mut self) {
        let next = if self.now_playing.is_some() {
            self.queue.get(self.queue_pos + 1)
        } else {
            match self.view {
                View::Playlist(p) => self.library.playlists[p].videos.first(),
                View::Search if matches!(self.phase, Phase::Results { .. }) => self.videos.first(),
                View::Search => None,
            }
        };
        // Live streams move on while paused, so a preload would start behind the live edge.
        let url = next.filter(|v| !v.id.is_empty() && !v.is_live()).map(Video::url);
        self.player.preload(&self.tools, url.as_deref());
    }

    fn play_index(&mut self, i: usize, ctx: &egui::Context) {
        if i < self.videos.len() {
            self.selected = Some(i);
            self.start_audio(self.videos.clone(), i, None, ctx);
            self.queue_playlist = None;
        }
    }

    fn play_playlist(&mut self, p: usize, i: usize, ctx: &egui::Context) {
        let videos = self.library.playlists[p].videos.clone();
        if i < videos.len() {
            self.list_selected = Some(i);
            self.start_audio(videos, i, None, ctx);
            self.queue_playlist = Some(p);
        }
    }

    fn open_playlist(&mut self, p: usize) {
        self.commit_rename();
        self.view = View::Playlist(p);
        self.list_selected = None;
        self.confirm_delete = None;
    }

    fn commit_rename(&mut self) {
        let (Some(name), View::Playlist(p)) = (self.renaming.take(), self.view) else { return };
        let name = name.trim();
        if !name.is_empty() {
            self.library.playlists[p].name = name.to_owned();
            self.library_changed();
        }
    }

    fn add_to_playlist(&mut self, video: Video, target: AddTarget) {
        let p = match target {
            AddTarget::Existing(p) => p,
            AddTarget::New(name) => {
                self.library.playlists.push(Playlist { name, videos: Vec::new() });
                self.library.playlists.len() - 1
            }
        };
        let playlist = &mut self.library.playlists[p];
        let verb = if playlist.add(&video) { "Added to" } else { "Already in" };
        let message = format!("{verb} {}", playlist.name);
        self.toast(message);
        self.library_changed();
    }

    fn delete_playlist(&mut self, p: usize) {
        self.library.playlists.remove(p);
        self.queue_playlist = match self.queue_playlist {
            Some(q) if q == p => None,
            Some(q) if q > p => Some(q - 1),
            q => q,
        };
        self.view = View::Search;
        self.library_changed();
    }

    fn library_changed(&mut self) {
        if let Err(e) = self.library.save() {
            self.toast(format!("Couldn't save playlists: {e}"));
        }
        self.sync_queue();
    }

    /// Keeps autoplay following edits to the playlist that's playing.
    fn sync_queue(&mut self) {
        let (Some(p), Some(current)) = (self.queue_playlist, &self.now_playing) else { return };
        (self.queue, self.queue_pos) =
            follow_playlist(&self.queue, self.queue_pos, current, &self.library.playlists[p].videos);
    }

    fn start_audio(&mut self, queue: Vec<Video>, pos: usize, url: Option<String>, ctx: &egui::Context) {
        let Some(video) = queue.get(pos).cloned() else { return };
        let url = url.unwrap_or_else(|| video.url());
        self.seek_drag = None;
        match self.player.play_audio(&self.tools, &url, ctx) {
            Ok(()) => {
                self.queue = queue;
                self.queue_pos = pos;
                self.now_playing = Some(video);
            }
            Err(e) => {
                self.now_playing = None;
                self.toast(format!("{e}. Install with: {}", yt::INSTALL_HINT));
            }
        }
    }

    fn skip(&mut self, delta: isize, ctx: &egui::Context) {
        if delta < 0 && self.player.status().position.unwrap_or(0.0) > RESTART_INSTEAD_OF_PREV {
            self.player.send(Control::SeekTo(0.0));
            return;
        }
        let Some(target) = self.queue_pos.checked_add_signed(delta) else { return };
        if target < self.queue.len() {
            let queue = std::mem::take(&mut self.queue);
            self.start_audio(queue, target, None, ctx);
        }
    }

    fn toggle_mute(&mut self) {
        match self.muted_from.take() {
            Some(v) => self.player.send(Control::SetVolume(v)),
            None => {
                self.muted_from = Some(self.player.volume().max(1.0));
                self.player.send(Control::SetVolume(0.0));
            }
        }
    }

    fn handle_keys(&mut self, ctx: &egui::Context, search_focused: bool) {
        if search_focused {
            if ctx.input(|i| i.key_pressed(Key::Escape)) {
                ctx.memory_mut(|m| m.surrender_focus(search_id()));
            }
            return;
        }
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let (slash, ctrl_l, enter, left, right, up, down, space) = ctx.input(|i| {
            (
                i.key_pressed(Key::Slash),
                i.modifiers.command && i.key_pressed(Key::L),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::ArrowUp),
                i.key_pressed(Key::ArrowDown),
                i.key_pressed(Key::Space),
            )
        });
        if slash || ctrl_l {
            self.focus_search = true;
        }
        if space && self.now_playing.is_some() {
            self.player.send(Control::TogglePause);
        }
        if let View::Playlist(p) = self.view {
            let n = self.library.playlists[p].videos.len();
            if n == 0 {
                return;
            }
            let next = if down {
                Some(self.list_selected.map_or(0, |c| (c + 1).min(n - 1)))
            } else if up {
                Some(self.list_selected.map_or(0, |c| c.saturating_sub(1)))
            } else {
                None
            };
            if let Some(next) = next {
                self.list_selected = Some(next);
                self.scroll_to_selected = true;
            }
            if enter {
                self.play_playlist(p, self.list_selected.unwrap_or(0), ctx);
            }
            return;
        }
        if self.videos.is_empty() || !matches!(self.phase, Phase::Results { .. }) {
            return;
        }
        let n = self.videos.len();
        let cur = self.selected.unwrap_or(0);
        let cols = self.columns.max(1);
        let next = if right {
            Some((cur + 1).min(n - 1))
        } else if left {
            Some(cur.saturating_sub(1))
        } else if down {
            Some(if cur + cols < n { cur + cols } else { cur })
        } else if up {
            Some(cur.checked_sub(cols).unwrap_or(cur))
        } else {
            None
        };
        if let Some(next) = next {
            self.selected = Some(next);
            self.scroll_to_selected = true;
        }
        if enter {
            self.play_index(cur, ctx);
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) -> bool {
        let full = ui.max_rect();
        let painter = ui.painter().clone();

        let mark = Rect::from_min_size(pos2(full.left(), full.center().y - 15.0), vec2(30.0, 30.0));
        paint_logo_mark(&painter, mark);
        let word = painter.text(
            pos2(mark.right() + 10.0, full.center().y),
            Align2::LEFT_CENTER,
            "fast",
            FontId::new(22.0, bold()),
            TEXT,
        );
        painter.text(word.right_center(), Align2::LEFT_CENTER, ".yt", FontId::new(22.0, bold()), ACCENT);

        let width = (full.width() - 2.0 * 160.0).clamp(240.0, 680.0);
        let left = (full.center().x - width / 2.0).max(full.left() + 140.0);
        let width = width.min(full.right() - left);
        let bar = Rect::from_min_size(pos2(left, full.center().y - 22.0), vec2(width, 44.0));

        let focused = ui.memory(|m| m.has_focus(search_id()));
        let glow = ui.ctx().animate_bool_with_time(Id::new("search-glow"), focused, 0.15);
        if glow > 0.0 {
            painter.add(
                Shadow { offset: [0, 0], blur: 22, spread: 0, color: ACCENT.gamma_multiply(0.22 * glow) }
                    .as_shape(bar, CornerRadius::same(22)),
            );
        }
        painter.rect(
            bar,
            CornerRadius::same(22),
            lerp_color(SURFACE, SURFACE_HI, glow),
            Stroke::new(1.0, lerp_color(SURFACE_HI, ACCENT.gamma_multiply(0.8), glow)),
            StrokeKind::Inside,
        );
        paint_search_icon(&painter, pos2(bar.left() + 24.0, bar.center().y), lerp_color(MUTED, TEXT, glow));

        let hint_w = if focused { 0.0 } else { 34.0 };
        if !focused {
            let key = Rect::from_center_size(pos2(bar.right() - 24.0, bar.center().y), vec2(22.0, 22.0));
            painter.rect_stroke(key, CornerRadius::same(6), Stroke::new(1.0, FAINT), StrokeKind::Inside);
            painter.text(key.center(), Align2::CENTER_CENTER, "/", FontId::proportional(13.0), MUTED);
        }

        let field =
            Rect::from_min_max(pos2(bar.left() + 44.0, bar.top()), pos2(bar.right() - 16.0 - hint_w, bar.bottom()));
        let mut submitted = false;
        ui.scope_builder(UiBuilder::new().max_rect(field), |ui| {
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let edit = egui::TextEdit::singleline(&mut self.query)
                    .id(search_id())
                    .frame(Frame::NONE)
                    .hint_text(egui::RichText::new("Search music").color(FAINT))
                    .font(FontId::proportional(16.5))
                    .text_color(TEXT)
                    .desired_width(f32::INFINITY);
                let resp = ui.add(edit);
                if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                    submitted = true;
                }
                if self.focus_search {
                    resp.request_focus();
                    self.focus_search = false;
                }
            });
        });

        if let Phase::Searching { .. } = self.phase {
            paint_sweep(ui, bar.shrink2(vec2(22.0, 0.0)), bar.bottom() - 1.0);
        }
        submitted
    }

    fn body(&mut self, ui: &mut Ui) {
        if let View::Playlist(p) = self.view {
            self.playlist_view(ui, p);
            return;
        }
        match &self.phase {
            Phase::Idle => self.hero(ui),
            Phase::Searching { .. } => skeleton_grid(ui),
            Phase::Failed(e) => {
                let e = e.clone();
                centered_message(ui, "Something went sideways", &e);
            }
            Phase::Results { took } => {
                if self.videos.is_empty() {
                    let q = self.shown_query.clone();
                    centered_message(ui, "No results", &format!("Nothing came back for “{q}”."));
                } else {
                    let took = *took;
                    self.results(ui, took);
                }
            }
        }
    }

    fn hero(&self, ui: &mut Ui) {
        let rect = ui.max_rect();
        let painter = ui.painter();
        let c = pos2(rect.center().x, rect.top() + rect.height() * 0.40);

        paint_logo_mark(painter, Rect::from_center_size(pos2(c.x, c.y - 70.0), vec2(64.0, 64.0)));
        painter.text(c, Align2::CENTER_CENTER, "What are we listening to?", FontId::new(34.0, bold()), TEXT);
        painter.text(
            pos2(c.x, c.y + 38.0),
            Align2::CENTER_CENTER,
            "No ads. No feed. Just search and play.",
            FontId::proportional(16.0),
            MUTED,
        );

        let keys: [(&str, &str); 4] = [("/", "search"), ("Enter", "play"), ("Space", "pause"), ("← ↑ → ↓", "move")];
        let font = FontId::proportional(13.0);
        let items: Vec<_> = keys
            .iter()
            .map(|(k, label)| {
                let kg = painter.layout_no_wrap(k.to_string(), FontId::new(12.5, semibold()), TEXT);
                let lg = painter.layout_no_wrap(label.to_string(), font.clone(), MUTED);
                (kg, lg)
            })
            .collect();
        let item_w = |(kg, lg): &(Arc<egui::Galley>, Arc<egui::Galley>)| kg.size().x + 16.0 + 8.0 + lg.size().x;
        let total: f32 = items.iter().map(item_w).sum::<f32>() + 28.0 * (items.len() - 1) as f32;
        let mut x = c.x - total / 2.0;
        let y = c.y + 92.0;
        for item in &items {
            let (kg, lg) = item;
            let key = Rect::from_min_size(pos2(x, y - 12.0), vec2(kg.size().x + 16.0, 24.0));
            painter.rect(key, CornerRadius::same(6), SURFACE, Stroke::new(1.0, SURFACE_HI), StrokeKind::Inside);
            painter.galley(key.center() - kg.size() / 2.0, kg.clone(), TEXT);
            painter.galley(pos2(key.right() + 8.0, y - lg.size().y / 2.0), lg.clone(), MUTED);
            x += item_w(item) + 28.0;
        }

        let mut missing = Vec::new();
        if self.tools.ytdlp.is_none() {
            missing.push("yt-dlp");
        }
        if self.tools.mpv.is_none() {
            missing.push("mpv");
        }
        if !missing.is_empty() {
            painter.text(
                pos2(c.x, y + 52.0),
                Align2::CENTER_CENTER,
                format!("Missing {}. Install with: {}", missing.join(" and "), yt::INSTALL_HINT),
                FontId::proportional(13.5),
                ACCENT_SOFT,
            );
        }
    }

    fn results(&mut self, ui: &mut Ui, took: Duration) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("“{}”", self.shown_query)).font(FontId::new(15.0, semibold())).color(TEXT),
            );
            ui.label(
                egui::RichText::new(format!("{} results  ·  {:.2}s", self.videos.len(), took.as_secs_f32()))
                    .size(13.5)
                    .color(MUTED),
            );
        });
        ui.add_space(14.0);

        let avail = ui.available_width() - 4.0;
        let cols = (((avail + GAP) / (MIN_CARD_W + GAP)).floor() as usize).max(1);
        self.columns = cols;
        let card_w = (avail - GAP * (cols - 1) as f32) / cols as f32;
        let card_h = card_w * 9.0 / 16.0 + 86.0;
        let playing_id = self.now_playing.as_ref().map(|v| v.id.clone());

        let mut clicked = None;
        let mut add = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            ui.add_space(6.0);
            for (row, chunk) in self.videos.chunks(cols).enumerate() {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    for (col, video) in chunk.iter().enumerate() {
                        let i = row * cols + col;
                        let selected = self.selected == Some(i);
                        let playing = playing_id.as_deref() == Some(video.id.as_str());
                        let (resp, add_button) = video_card(ui, video, vec2(card_w, card_h), selected, playing);
                        let menus = [add_button.map(|b| Popup::menu(&b)), Some(Popup::context_menu(&resp))];
                        for popup in menus.into_iter().flatten() {
                            let shown = popup
                                .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
                                .show(|ui| add_menu(ui, &self.library.playlists, &mut self.new_playlist_name));
                            if let Some(target) = shown.and_then(|r| r.inner) {
                                add = Some((i, target));
                            }
                        }
                        if selected && self.scroll_to_selected {
                            ui.scroll_to_rect(resp.rect.expand(16.0), None);
                        }
                        if resp.hovered() && ui.input(|inp| inp.pointer.delta() != Vec2::ZERO) {
                            self.selected = Some(i);
                        }
                        if resp.clicked() {
                            clicked = Some(i);
                        }
                    }
                });
                ui.add_space(GAP - 4.0);
            }
            ui.add_space(24.0);
        });
        self.scroll_to_selected = false;
        if let Some((i, target)) = add {
            self.add_to_playlist(self.videos[i].clone(), target);
        }
        if let Some(i) = clicked {
            self.play_index(i, &ui.ctx().clone());
        }
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        let w = ui.available_width();
        ui.add_space(6.0);
        if nav_row(ui, w, paint_search_icon, "Search", None, self.view == View::Search, false).clicked() {
            self.commit_rename();
            self.view = View::Search;
        }
        ui.add_space(18.0);

        let (header, _) = ui.allocate_exact_size(vec2(w, 26.0), Sense::hover());
        let painter = ui.painter().clone();
        let label_pos = pos2(header.left() + 12.0, header.center().y);
        painter.text(label_pos, Align2::LEFT_CENTER, "PLAYLISTS", FontId::new(11.5, bold()), FAINT);
        let plus = Rect::from_center_size(pos2(header.right() - 14.0, header.center().y), vec2(26.0, 26.0));
        let new = icon_button(ui, plus, Id::new("new-playlist")).on_hover_text("New playlist");
        paint_plus(&painter, plus.center(), 5.5, if new.hovered() { TEXT } else { MUTED });
        if new.clicked() {
            let name = self.library.default_name();
            self.library.playlists.push(Playlist { name, videos: Vec::new() });
            self.open_playlist(self.library.playlists.len() - 1);
            self.start_rename(String::new());
            self.library_changed();
        }
        ui.add_space(4.0);

        let mut open = None;
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, playlist) in self.library.playlists.iter().enumerate() {
                let selected = self.view == View::Playlist(i);
                let playing = self.queue_playlist == Some(i) && self.now_playing.is_some();
                let count = Some(playlist.videos.len());
                if nav_row(ui, w, paint_note, &playlist.name, count, selected, playing).clicked() {
                    open = Some(i);
                }
            }
        });
        if let Some(i) = open {
            self.open_playlist(i);
        }
    }

    fn start_rename(&mut self, initial: String) {
        self.renaming = Some(initial);
        self.focus_rename = true;
    }

    fn playlist_view(&mut self, ui: &mut Ui, p: usize) {
        let ctx = ui.ctx().clone();
        ui.add_space(8.0);
        let (header, _) = ui.allocate_exact_size(vec2(ui.available_width(), 66.0), Sense::hover());
        let cy = header.top() + 20.0;
        let mut right = header.right() - 4.0;
        let empty = self.library.playlists[p].videos.is_empty();

        self.confirm_delete = self.confirm_delete.filter(|at| at.elapsed() < CONFIRM_DELETE_FOR);
        let confirming = self.confirm_delete.is_some();
        let (label, pill) = if confirming { ("Click again to delete", Pill::Danger) } else { ("Delete", Pill::Plain) };
        let delete = pill_button(ui, &mut right, cy, "delete", label, pill, true);
        // A double click must not count as the confirmation.
        if delete.clicked() && !delete.double_clicked() {
            if confirming {
                self.delete_playlist(p);
                return;
            }
            self.confirm_delete = Some(Instant::now());
        }
        if self.confirm_delete.is_some() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        if pill_button(ui, &mut right, cy, "rename", "Rename", Pill::Plain, true).clicked() {
            let name = self.library.playlists[p].name.clone();
            self.start_rename(name);
        }
        if pill_button(ui, &mut right, cy, "play-all", "Play", Pill::Play, !empty).clicked() {
            self.play_playlist(p, 0, &ctx);
        }

        let title_rect = Rect::from_min_max(header.min, pos2(right - 16.0, header.top() + 40.0));
        let painter = ui.painter().clone();
        let name = self.library.playlists[p].name.clone();
        let mut finished_rename = None;
        if let Some(buffer) = &mut self.renaming {
            ui.scope_builder(UiBuilder::new().max_rect(title_rect), |ui| {
                let edit = egui::TextEdit::singleline(buffer)
                    .font(FontId::new(22.0, bold()))
                    .hint_text(name.as_str())
                    .desired_width(f32::INFINITY);
                let resp = ui.add(edit);
                // Requested after `add`: egui drops focus requested earlier in a frame with a click elsewhere.
                if std::mem::take(&mut self.focus_rename) {
                    resp.request_focus();
                }
                if resp.lost_focus() {
                    finished_rename = Some(!ui.input(|i| i.key_pressed(Key::Escape)));
                }
            });
        } else {
            let title = single_line(&painter, &name, FontId::new(28.0, bold()), TEXT, title_rect.width());
            painter.galley(title_rect.min, title, TEXT);
        }
        match finished_rename {
            Some(true) => self.commit_rename(),
            Some(false) => self.renaming = None,
            None => {}
        }
        let summary = self.library.playlists[p].summary();
        let summary_pos = pos2(header.left(), header.top() + 52.0);
        painter.text(summary_pos, Align2::LEFT_CENTER, summary, FontId::proportional(13.5), MUTED);
        ui.add_space(10.0);

        if empty {
            centered_message(ui, "Nothing here yet", "Hover over any search result and click + to add it here.");
            return;
        }

        let playing_id = self.now_playing.as_ref().map(|v| v.id.clone());
        let dragging = egui::DragAndDrop::has_payload_of_type::<TrackDrag>(&ctx);
        let (mut play, mut remove, mut moved) = (None, None, None);
        let videos = &self.library.playlists[p].videos;
        egui::ScrollArea::vertical().id_salt(("playlist", p)).auto_shrink(false).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let w = ui.available_width();
            for (i, video) in videos.iter().enumerate() {
                let (rect, resp) = ui.allocate_exact_size(vec2(w, ROW_H), Sense::click_and_drag());
                let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
                resp.dnd_set_drag_payload(TrackDrag { playlist: p, index: i });
                let selected = self.list_selected == Some(i);
                if selected && self.scroll_to_selected {
                    ui.scroll_to_rect(rect.expand(8.0), None);
                }
                if resp.hovered() && ui.input(|inp| inp.pointer.delta() != Vec2::ZERO) {
                    self.list_selected = Some(i);
                }
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let hot = !dragging && (ui.rect_contains_pointer(rect) || selected);
                let playing = playing_id.as_deref() == Some(video.id.as_str());
                if track_row(ui, rect, i, video, hot, playing).is_some_and(|r| r.clicked()) {
                    remove = Some(i);
                } else if resp.clicked() {
                    play = Some(i);
                }
                if resp.dnd_hover_payload::<TrackDrag>().is_some() {
                    let above = ui.input(|inp| inp.pointer.hover_pos()).is_some_and(|pos| pos.y < rect.center().y);
                    let y = if above { rect.top() } else { rect.bottom() };
                    ui.painter().hline(rect.x_range(), y, Stroke::new(2.0, ACCENT));
                    if let Some(drag) = resp.dnd_release_payload::<TrackDrag>()
                        && drag.playlist == p
                        && drag.index < videos.len()
                    {
                        moved = Some((drag.index, if above { i } else { i + 1 }));
                    }
                }
            }
            ui.add_space(24.0);
        });
        self.scroll_to_selected = false;
        if dragging {
            ctx.set_cursor_icon(CursorIcon::Grabbing);
        }

        if let Some(i) = remove {
            self.library.playlists[p].videos.remove(i);
            self.list_selected = None;
            self.library_changed();
        } else if let Some((from, before)) = moved {
            self.list_selected = Some(self.library.playlists[p].move_video(from, before));
            self.library_changed();
        } else if let Some(i) = play {
            self.play_playlist(p, i, &ctx);
        }
    }

    fn player_bar(&mut self, ui: &mut Ui) {
        let Some(video) = self.now_playing.clone() else { return };
        let ctx = ui.ctx().clone();
        let status = self.player.status();
        let full = ui.max_rect();
        let painter = ui.painter().clone();

        let thumb = Rect::from_min_size(pos2(full.left(), full.center().y - 30.0), vec2(107.0, 60.0));
        painter.rect_filled(thumb, CornerRadius::same(8), SURFACE_HI);
        if !video.id.is_empty() {
            egui::Image::new(video.thumbnail_url())
                .corner_radius(CornerRadius::same(8))
                .show_loading_spinner(false)
                .paint_at(ui, thumb);
        }

        let controls_w = (full.width() * 0.42).clamp(280.0, 560.0);
        let cx = full.center().x;
        let info_left = thumb.right() + 14.0;
        let info_w = (cx - controls_w / 2.0 - 24.0 - info_left).max(60.0);
        let playing = status.position.is_some() && !status.paused;
        let eq_w = if playing { 22.0 } else { 0.0 };
        let title = single_line(&painter, &video.title, FontId::new(14.5, semibold()), TEXT, info_w - eq_w);
        let title_h = title.size().y;
        painter.galley(pos2(info_left, full.center().y - title_h - 1.0), title, TEXT);
        if playing {
            paint_equalizer(
                &painter,
                pos2(info_left + info_w - 14.0, full.center().y - 10.0),
                ui.input(|i| i.time) as f32,
            );
            ctx.request_repaint_after(Duration::from_millis(50));
        }
        let mut sub = video.channel_name().to_owned();
        if self.queue.len() > 1 {
            let up_next = if self.queue_pos + 1 < self.queue.len() { "  ·  autoplay on" } else { "" };
            sub = format!("{sub}{up_next}");
        }
        let sub = single_line(&painter, &sub, FontId::proportional(13.0), MUTED, info_w);
        painter.galley(pos2(info_left, full.center().y + 4.0), sub, MUTED);

        let cy = full.center().y - 13.0;
        let play_rect = Rect::from_center_size(pos2(cx, cy), vec2(40.0, 40.0));
        let resp = icon_button(ui, play_rect, Id::new("play-pause"));
        let hover = resp.hovered() as u8 as f32;
        painter.circle_filled(play_rect.center(), 20.0 + 1.5 * hover, if hover > 0.0 { ACCENT_SOFT } else { ACCENT });
        if status.paused {
            paint_play(&painter, play_rect.center() + vec2(1.5, 0.0), 8.0, Color32::WHITE);
        } else {
            paint_pause(&painter, play_rect.center(), Color32::WHITE);
        }
        if resp.clicked() {
            self.player.send(Control::TogglePause);
        }

        let has_prev = self.queue_pos > 0 || status.position.unwrap_or(0.0) > RESTART_INSTEAD_OF_PREV;
        let has_next = self.queue_pos + 1 < self.queue.len();
        for (dx, dir, enabled) in [(-52.0, -1isize, has_prev), (52.0, 1, has_next)] {
            let r = Rect::from_center_size(pos2(cx + dx, cy), vec2(32.0, 32.0));
            let resp = icon_button(ui, r, Id::new(("skip", dir)));
            let color = if !enabled {
                FAINT
            } else if resp.hovered() {
                TEXT
            } else {
                MUTED
            };
            paint_skip(&painter, r.center(), dir > 0, color);
            if resp.clicked() && enabled {
                self.skip(dir, &ctx);
                return;
            }
        }

        let seek_y = full.center().y + 24.0;
        let time_w = 46.0;
        let seek = Rect::from_center_size(pos2(cx, seek_y), vec2(controls_w - 2.0 * time_w, 4.0));
        let duration = status.duration.filter(|d| *d > 0.0);
        let hit = ui.interact(seek.expand2(vec2(0.0, 9.0)), Id::new("seek"), Sense::click_and_drag());
        let pointer = hit.interact_pointer_pos().map(|p| ((p.x - seek.left()) / seek.width()).clamp(0.0, 1.0) as f64);
        if let Some(d) = duration {
            if hit.clicked() || hit.drag_stopped() {
                if let Some(f) = pointer.or(self.seek_drag) {
                    self.player.send(Control::SeekTo(f * d));
                }
                self.seek_drag = None;
            } else if hit.is_pointer_button_down_on() {
                self.seek_drag = pointer.or(self.seek_drag);
            }
        }
        let shown = self.seek_drag.zip(duration).map(|(f, d)| f * d).or(status.position);
        let active = hit.hovered() || self.seek_drag.is_some();
        let thick = if active { 6.0 } else { 4.0 };
        let track = Rect::from_center_size(seek.center(), vec2(seek.width(), thick));
        painter.rect_filled(track, CornerRadius::same(3), SURFACE_HI);
        match (shown, duration) {
            (None, _) => paint_sweep(ui, track, track.center().y),
            (Some(pos), Some(d)) => {
                let x = track.left() + track.width() * (pos / d).clamp(0.0, 1.0) as f32;
                painter.rect_filled(Rect::from_min_max(track.min, pos2(x, track.max.y)), CornerRadius::same(3), ACCENT);
                if active {
                    painter.circle_filled(pos2(x, track.center().y), 7.0, Color32::WHITE);
                    hit.clone().on_hover_cursor(CursorIcon::PointingHand);
                }
            }
            (Some(_), None) => {
                painter.rect_filled(track, CornerRadius::same(3), ACCENT.gamma_multiply(0.6));
            }
        }
        let small = FontId::proportional(12.0);
        let left_label = match shown {
            Some(_) if status.buffering => "Buffering".into(),
            Some(pos) => fmt_time(pos),
            None => "Loading".into(),
        };
        if status.buffering && shown.is_some() {
            paint_sweep(ui, track, track.center().y);
        }
        let right_label = match (duration, shown) {
            (Some(d), _) => fmt_time(d),
            (None, Some(_)) => "LIVE".into(),
            (None, None) => String::new(),
        };
        painter.text(pos2(seek.left() - 10.0, seek_y), Align2::RIGHT_CENTER, left_label, small.clone(), MUTED);
        painter.text(pos2(seek.right() + 10.0, seek_y), Align2::LEFT_CENTER, right_label, small, MUTED);

        let close = Rect::from_center_size(pos2(full.right() - 14.0, full.center().y), vec2(28.0, 28.0));
        let close_resp = icon_button(ui, close, Id::new("close")).on_hover_text("Stop");
        paint_close(&painter, close.center(), if close_resp.hovered() { TEXT } else { MUTED });

        let vol_w = (full.right() - 40.0 - (cx + controls_w / 2.0 + 60.0)).clamp(0.0, 110.0);
        if vol_w > 40.0 {
            let vol = Rect::from_min_size(pos2(close.left() - 18.0 - vol_w, full.center().y - 2.0), vec2(vol_w, 4.0));
            let speaker = Rect::from_center_size(pos2(vol.left() - 20.0, vol.center().y), vec2(26.0, 26.0));
            let speaker_resp = icon_button(ui, speaker, Id::new("mute"));
            let volume = status.volume.clamp(0.0, 100.0);
            paint_speaker(&painter, speaker.center(), volume, if speaker_resp.hovered() { TEXT } else { MUTED });
            if speaker_resp.clicked() {
                self.toggle_mute();
            }
            let vhit = ui.interact(vol.expand2(vec2(4.0, 9.0)), Id::new("volume"), Sense::click_and_drag());
            if (vhit.is_pointer_button_down_on() || vhit.clicked())
                && let Some(p) = vhit.interact_pointer_pos()
            {
                let v = (((p.x - vol.left()) / vol.width()).clamp(0.0, 1.0) * 100.0).round() as f64;
                if (v - volume).abs() >= 1.0 {
                    self.muted_from = None;
                    self.player.send(Control::SetVolume(v));
                }
            }
            let scroll = if vhit.hovered() { ui.input(|i| i.smooth_scroll_delta.y) } else { 0.0 };
            if scroll != 0.0 {
                self.muted_from = None;
                self.player.send(Control::SetVolume((volume + scroll as f64 * 0.1).clamp(0.0, 100.0)));
            }
            let vactive = vhit.hovered() || vhit.is_pointer_button_down_on();
            let vtrack = Rect::from_center_size(vol.center(), vec2(vol.width(), if vactive { 6.0 } else { 4.0 }));
            painter.rect_filled(vtrack, CornerRadius::same(3), SURFACE_HI);
            let vx = vtrack.left() + vtrack.width() * (volume / 100.0) as f32;
            painter.rect_filled(
                Rect::from_min_max(vtrack.min, pos2(vx, vtrack.max.y)),
                CornerRadius::same(3),
                if vactive { ACCENT } else { TEXT },
            );
            if vactive {
                painter.circle_filled(pos2(vx, vtrack.center().y), 6.0, Color32::WHITE);
            }
        }

        if close_resp.clicked() {
            self.player.stop();
            self.now_playing = None;
        }
    }

    fn paint_toast(&mut self, ctx: &egui::Context) {
        let Some((text, at)) = &self.toast else { return };
        let age = at.elapsed();
        if age > TOAST_FOR {
            self.toast = None;
            return;
        }
        let secs = age.as_secs_f32();
        let fade_in = (secs / 0.18).min(1.0);
        let fade_out = ((TOAST_FOR.as_secs_f32() - secs) / 0.4).min(1.0);
        let a = ease_out(fade_in.min(fade_out));

        let painter = ctx.layer_painter(LayerId::new(Order::Foreground, Id::new("toast")));
        let screen = ctx.content_rect();
        let mut job = LayoutJob::simple_singleline(text.clone(), FontId::new(14.0, semibold()), TEXT.gamma_multiply(a));
        job.wrap.max_width = (screen.width() - 80.0).min(620.0);
        job.wrap.max_rows = 1;
        job.wrap.break_anywhere = true;
        let galley = painter.layout_job(job);
        let size = galley.size() + vec2(36.0, 22.0);
        let bottom = if self.now_playing.is_some() { PLAYER_BAR_H } else { 0.0 };
        let center = pos2(screen.center().x, screen.bottom() - bottom - 44.0 + 12.0 * (1.0 - a));
        let rect = Rect::from_center_size(center, size);
        painter.add(
            Shadow { offset: [0, 10], blur: 30, spread: 0, color: Color32::from_black_alpha((140.0 * a) as u8) }
                .as_shape(rect, CornerRadius::same(22)),
        );
        painter.rect(
            rect,
            CornerRadius::same(22),
            SURFACE_HI.gamma_multiply(a),
            Stroke::new(1.0, ACCENT.gamma_multiply(0.5 * a)),
            StrokeKind::Inside,
        );
        painter.galley(rect.center() - galley.size() / 2.0, galley, TEXT);
        ctx.request_repaint();
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        self.prefetch();
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let search_focused = ctx.memory(|m| m.has_focus(search_id()));
        self.handle_keys(&ctx, search_focused);

        let mut submitted = false;
        egui::Panel::top("top")
            .exact_size(76.0)
            .frame(Frame::new().fill(BG).inner_margin(Margin::symmetric(28, 0)))
            .show(ui, |ui| submitted = self.top_bar(ui));
        if submitted {
            self.submit(&ctx);
        }

        if self.now_playing.is_some() {
            egui::Panel::bottom("player")
                .exact_size(PLAYER_BAR_H)
                .frame(Frame::new().fill(PLAYER_BG).inner_margin(Margin::symmetric(22, 0)))
                .show(ui, |ui| self.player_bar(ui));
        }

        if !self.library.playlists.is_empty() {
            egui::Panel::left("library")
                .exact_size(SIDEBAR_W)
                .resizable(false)
                .frame(Frame::new().fill(BG).inner_margin(Margin { left: 16, right: 12, top: 6, bottom: 12 }))
                .show(ui, |ui| self.sidebar(ui));
        }

        egui::CentralPanel::default()
            .frame(Frame::new().fill(BG).inner_margin(Margin { left: 28, right: 24, top: 6, bottom: 0 }))
            .show(ui, |ui| self.body(ui));

        self.paint_toast(&ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.player.stop();
    }
}

/// A removed current song keeps its place ahead of the next upcoming song still listed.
fn follow_playlist(queue: &[Video], pos: usize, current: &Video, playlist: &[Video]) -> (Vec<Video>, usize) {
    let mut videos = playlist.to_vec();
    let at = |id: &str| videos.iter().position(|v| v.id == id);
    if let Some(pos) = at(&current.id) {
        return (videos, pos);
    }
    let pos = queue.iter().skip(pos + 1).find_map(|next| at(&next.id)).unwrap_or(videos.len());
    videos.insert(pos, current.clone());
    (videos, pos)
}

fn search_id() -> Id {
    Id::new("search")
}

fn icon_button(ui: &mut Ui, rect: Rect, id: Id) -> Response {
    ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand)
}

fn video_card(ui: &mut Ui, video: &Video, size: Vec2, selected: bool, playing: bool) -> (Response, Option<Response>) {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    if !ui.is_rect_visible(rect) {
        return (resp, None);
    }
    // Not `hovered()`, which turns off while the pointer is over the add button.
    let hot = ui.rect_contains_pointer(rect) || selected;
    let t = ease_out(ui.ctx().animate_bool_with_time(resp.id.with("hot"), hot, 0.14));
    let painter = &ui.painter().clone();

    let lift = -3.0 * t;
    let back = rect.expand(8.0).translate(vec2(0.0, lift));
    if t > 0.0 {
        painter.add(
            Shadow { offset: [0, 14], blur: 36, spread: 0, color: Color32::from_black_alpha((150.0 * t) as u8) }
                .as_shape(back, CornerRadius::same(THUMB_RADIUS + 4)),
        );
        painter.rect_filled(back, CornerRadius::same(THUMB_RADIUS + 4), SURFACE.gamma_multiply(t));
    }

    let thumb = Rect::from_min_size(rect.min + vec2(0.0, lift), vec2(rect.width(), rect.width() * 9.0 / 16.0));
    painter.rect_filled(thumb, CornerRadius::same(THUMB_RADIUS), SURFACE_HI);
    egui::Image::new(video.thumbnail_url())
        .corner_radius(CornerRadius::same(THUMB_RADIUS))
        .show_loading_spinner(false)
        .paint_at(ui, thumb);

    if t > 0.0 {
        painter.rect_filled(thumb, CornerRadius::same(THUMB_RADIUS), Color32::from_black_alpha((70.0 * t) as u8));
        let r = 18.0 + 8.0 * t;
        let c = thumb.center();
        painter.circle_filled(c, r, ACCENT.gamma_multiply(0.92 * t));
        paint_play(painter, c + vec2(r * 0.08, 0.0), r * 0.42, Color32::WHITE.gamma_multiply(t));
    }
    let add_rect = Rect::from_center_size(pos2(thumb.right() - 22.0, thumb.top() + 22.0), vec2(30.0, 30.0));
    let add = icon_button(ui, add_rect, resp.id.with("add")).on_hover_text("Add to playlist");
    let menu_open = Popup::is_id_open(ui.ctx(), Popup::default_response_id(&add));
    let a = if menu_open { 1.0 } else { t };
    if a > 0.0 {
        let fill = if add.hovered() || menu_open { ACCENT } else { Color32::from_black_alpha((170.0 * a) as u8) };
        painter.circle_filled(add_rect.center(), 15.0, fill);
        paint_plus(painter, add_rect.center(), 6.0, Color32::WHITE.gamma_multiply(a));
    }
    if selected {
        painter.rect_stroke(
            thumb.expand(1.0),
            CornerRadius::same(THUMB_RADIUS + 1),
            Stroke::new(2.0, ACCENT),
            StrokeKind::Outside,
        );
    }
    if playing {
        let g = painter.layout_no_wrap("NOW PLAYING".into(), FontId::new(11.0, bold()), Color32::WHITE);
        let pill = Rect::from_min_size(thumb.min + vec2(10.0, 10.0), g.size() + vec2(32.0, 8.0));
        painter.rect_filled(pill, CornerRadius::same(7), ACCENT);
        paint_equalizer(painter, pos2(pill.left() + 9.0, pill.center().y - 5.0), ui.input(|i| i.time) as f32);
        painter.galley(pos2(pill.left() + 24.0, pill.center().y - g.size().y / 2.0), g, Color32::WHITE);
    }

    if let Some(label) = video.duration_label() {
        let live = video.is_live();
        let g = painter.layout_no_wrap(label, FontId::new(12.0, semibold()), Color32::WHITE);
        let badge =
            Rect::from_min_size(thumb.max - g.size() - vec2(10.0 + 14.0, 10.0 + 6.0), g.size() + vec2(14.0, 6.0));
        let fill = if live { ACCENT } else { Color32::from_black_alpha(200) };
        painter.rect_filled(badge, CornerRadius::same(6), fill);
        painter.galley(badge.center() - g.size() / 2.0, g, Color32::WHITE);
    }

    let text_left = pos2(thumb.left() + 2.0, thumb.bottom() + 12.0);
    let mut job = LayoutJob::simple(video.title.clone(), FontId::new(15.5, semibold()), TEXT, rect.width() - 4.0);
    job.wrap.max_rows = 2;
    let title = painter.layout_job(job);
    let title_h = title.size().y;
    painter.galley(text_left, title, TEXT);

    let meta = single_line(painter, &video.meta_line(), FontId::proportional(13.5), MUTED, rect.width() - 4.0);
    painter.galley(text_left + vec2(0.0, title_h + 5.0), meta, MUTED);

    (resp, Some(add))
}

fn add_menu(ui: &mut Ui, playlists: &[Playlist], new_name: &mut String) -> Option<AddTarget> {
    ui.set_min_width(220.0);
    let mut target = None;
    ui.label(egui::RichText::new("Add to playlist").size(12.5).color(MUTED));
    for (i, playlist) in playlists.iter().enumerate() {
        if ui.button(&playlist.name).clicked() {
            target = Some(AddTarget::Existing(i));
        }
    }
    if !playlists.is_empty() {
        ui.separator();
    }
    let edit = ui.add(egui::TextEdit::singleline(new_name).hint_text("New playlist name").desired_width(f32::INFINITY));
    let entered = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
    let name = new_name.trim();
    let create = ui.add_enabled(!name.is_empty(), egui::Button::new("Create playlist")).clicked();
    if (entered || create) && !name.is_empty() {
        target = Some(AddTarget::New(name.to_owned()));
        new_name.clear();
    } else if playlists.is_empty() && !edit.has_focus() {
        // After the Enter check: `lost_focus` is computed live, so refocusing first would hide the Enter.
        edit.request_focus();
    }
    if target.is_some() {
        ui.close();
    }
    target
}

fn nav_row(
    ui: &mut Ui,
    width: f32,
    icon: fn(&egui::Painter, Pos2, Color32),
    label: &str,
    count: Option<usize>,
    selected: bool,
    playing: bool,
) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 38.0), Sense::click());
    let resp = resp.on_hover_cursor(CursorIcon::PointingHand);
    let painter = ui.painter();
    let hovered = resp.hovered();
    if selected || hovered {
        painter.rect_filled(rect, CornerRadius::same(10), if selected { SURFACE_HI } else { SURFACE });
    }
    let color = if selected || hovered { TEXT } else { MUTED };
    icon(painter, pos2(rect.left() + 22.0, rect.center().y), if selected { ACCENT } else { color });

    let right = rect.right() - 12.0;
    let trailing = if playing {
        paint_equalizer(painter, pos2(right - 10.5, rect.center().y - 5.0), ui.input(|i| i.time) as f32);
        18.0
    } else if let Some(n) = count {
        let pos = pos2(right, rect.center().y);
        painter.text(pos, Align2::RIGHT_CENTER, n.to_string(), FontId::proportional(12.5), FAINT).width() + 8.0
    } else {
        0.0
    };
    let left = rect.left() + 40.0;
    let text = single_line(painter, label, FontId::new(14.0, semibold()), color, right - trailing - left);
    painter.galley(pos2(left, rect.center().y - text.size().y / 2.0), text, color);
    resp
}

enum Pill {
    Play,
    Plain,
    Danger,
}

/// Lays out right to left: places the pill so it ends at `right`, then moves `right` past it.
fn pill_button(ui: &mut Ui, right: &mut f32, cy: f32, id: &str, label: &str, pill: Pill, enabled: bool) -> Response {
    let painter = &ui.painter().clone();
    let galley = painter.layout_no_wrap(label.to_owned(), FontId::new(13.5, semibold()), TEXT);
    let icon_w = if matches!(pill, Pill::Play) { 16.0 } else { 0.0 };
    let rect = Rect::from_min_max(pos2(*right - galley.size().x - icon_w - 32.0, cy - 17.0), pos2(*right, cy + 17.0));
    *right = rect.left() - 10.0;

    let resp = ui.interact(rect, Id::new(("pill", id)), if enabled { Sense::click() } else { Sense::hover() });
    let resp = if enabled { resp.on_hover_cursor(CursorIcon::PointingHand) } else { resp };
    let hovered = resp.hovered();
    let (fill, text) = match pill {
        Pill::Play => (if hovered { ACCENT_SOFT } else { ACCENT }, Color32::WHITE),
        Pill::Plain => (if hovered { SURFACE_HI } else { SURFACE }, if hovered { TEXT } else { MUTED }),
        Pill::Danger => (ACCENT.gamma_multiply(0.2), ACCENT_SOFT),
    };
    let alpha = if enabled { 1.0 } else { 0.4 };
    painter.rect_filled(rect, CornerRadius::same(17), fill.gamma_multiply(alpha));
    let mut x = rect.left() + 16.0;
    if icon_w > 0.0 {
        paint_play(painter, pos2(x + 5.0, rect.center().y), 5.5, text.gamma_multiply(alpha));
        x += icon_w;
    }
    painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, text.gamma_multiply(alpha));
    resp
}

fn track_row(ui: &mut Ui, rect: Rect, i: usize, video: &Video, hot: bool, playing: bool) -> Option<Response> {
    let painter = &ui.painter().clone();
    let cy = rect.center().y;
    if hot {
        painter.rect_filled(rect.shrink2(vec2(0.0, 2.0)), CornerRadius::same(10), SURFACE);
    }
    if playing {
        paint_equalizer(painter, pos2(rect.left() + 17.0, cy - 5.0), ui.input(|inp| inp.time) as f32);
    } else {
        let pos = pos2(rect.left() + 22.0, cy);
        painter.text(pos, Align2::CENTER_CENTER, (i + 1).to_string(), FontId::proportional(13.5), MUTED);
    }

    let thumb = Rect::from_min_size(pos2(rect.left() + 44.0, cy - 24.0), vec2(85.0, 48.0));
    painter.rect_filled(thumb, CornerRadius::same(6), SURFACE_HI);
    egui::Image::new(video.thumbnail_url())
        .corner_radius(CornerRadius::same(6))
        .show_loading_spinner(false)
        .paint_at(ui, thumb);

    let remove = Rect::from_center_size(pos2(rect.right() - 22.0, cy), vec2(28.0, 28.0));
    let mut text_right = remove.left() - 10.0;
    if let Some(label) = video.duration_label() {
        let pos = pos2(text_right, cy);
        text_right = painter.text(pos, Align2::RIGHT_CENTER, label, FontId::proportional(13.0), MUTED).left() - 16.0;
    }
    let left = thumb.right() + 14.0;
    let title_color = if playing { ACCENT_SOFT } else { TEXT };
    let title = single_line(painter, &video.title, FontId::new(14.5, semibold()), title_color, text_right - left);
    painter.galley(pos2(left, cy - title.size().y - 1.0), title, title_color);
    let channel = single_line(painter, video.channel_name(), FontId::proportional(13.0), MUTED, text_right - left);
    painter.galley(pos2(left, cy + 3.0), channel, MUTED);

    hot.then(|| {
        let resp = icon_button(ui, remove, Id::new(("remove-track", i))).on_hover_text("Remove from playlist");
        paint_close(painter, remove.center(), if resp.hovered() { TEXT } else { MUTED });
        resp
    })
}

fn single_line(painter: &egui::Painter, text: &str, font: FontId, color: Color32, width: f32) -> Arc<egui::Galley> {
    let mut job = LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap.max_width = width.max(1.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    painter.layout_job(job)
}

fn skeleton_grid(ui: &mut Ui) {
    ui.add_space(34.0);
    let avail = ui.available_width() - 4.0;
    let cols = (((avail + GAP) / (MIN_CARD_W + GAP)).floor() as usize).max(1);
    let card_w = (avail - GAP * (cols - 1) as f32) / cols as f32;
    let thumb_h = card_w * 9.0 / 16.0;
    let time = ui.input(|i| i.time) as f32;
    let top = ui.cursor().top();
    let painter = ui.painter();
    for i in 0..cols * 3 {
        let (row, col) = (i / cols, i % cols);
        let x = ui.max_rect().left() + col as f32 * (card_w + GAP);
        let y = top + row as f32 * (thumb_h + 86.0 + GAP - 4.0);
        let pulse = 0.5 + 0.5 * (time * 3.2 - i as f32 * 0.35).sin();
        let fill = lerp_color(SURFACE, SURFACE_HI, pulse);
        painter.rect_filled(
            Rect::from_min_size(pos2(x, y), vec2(card_w, thumb_h)),
            CornerRadius::same(THUMB_RADIUS),
            fill,
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(x, y + thumb_h + 14.0), vec2(card_w * 0.86, 13.0)),
            CornerRadius::same(6),
            fill,
        );
        painter.rect_filled(
            Rect::from_min_size(pos2(x, y + thumb_h + 36.0), vec2(card_w * 0.52, 11.0)),
            CornerRadius::same(6),
            fill,
        );
    }
    ui.ctx().request_repaint();
}

fn centered_message(ui: &mut Ui, title: &str, detail: &str) {
    let rect = ui.max_rect();
    let c = pos2(rect.center().x, rect.top() + rect.height() * 0.38);
    let painter = ui.painter();
    painter.text(c, Align2::CENTER_CENTER, title, FontId::new(24.0, bold()), TEXT);
    let mut job =
        LayoutJob::simple(detail.to_owned(), FontId::proportional(14.5), MUTED, (rect.width() - 80.0).min(640.0));
    job.halign = egui::Align::Center;
    let g = painter.layout_job(job);
    painter.galley(pos2(c.x, c.y + 26.0), g, MUTED);
}

fn paint_sweep(ui: &Ui, span: Rect, y: f32) {
    let t = ui.input(|i| i.time) as f32;
    let w = span.width() * 0.28;
    let x = span.left() + (span.width() - w) * (0.5 + 0.5 * (t * 2.4).sin());
    ui.painter().line_segment([pos2(x, y), pos2(x + w, y)], Stroke::new(2.0, ACCENT));
    ui.ctx().request_repaint();
}

fn paint_logo_mark(painter: &egui::Painter, rect: Rect) {
    let r = (rect.width() * 0.28) as u8;
    painter.add(
        Shadow { offset: [0, 4], blur: 18, spread: 0, color: ACCENT.gamma_multiply(0.35) }
            .as_shape(rect, CornerRadius::same(r)),
    );
    painter.rect_filled(rect, CornerRadius::same(r), ACCENT);
    paint_play(painter, rect.center() + vec2(rect.width() * 0.03, 0.0), rect.width() * 0.2, Color32::WHITE);
}

fn paint_play(painter: &egui::Painter, c: Pos2, s: f32, color: Color32) {
    painter.add(egui::Shape::convex_polygon(
        vec![pos2(c.x - s * 0.8, c.y - s), pos2(c.x + s, c.y), pos2(c.x - s * 0.8, c.y + s)],
        color,
        Stroke::NONE,
    ));
}

fn paint_pause(painter: &egui::Painter, c: Pos2, color: Color32) {
    for dx in [-4.5, 4.5] {
        painter.rect_filled(Rect::from_center_size(c + vec2(dx, 0.0), vec2(4.5, 15.0)), CornerRadius::same(1), color);
    }
}

fn paint_skip(painter: &egui::Painter, c: Pos2, forward: bool, color: Color32) {
    let d = if forward { 1.0 } else { -1.0 };
    painter.add(egui::Shape::convex_polygon(
        vec![pos2(c.x - 6.0 * d, c.y - 7.0), pos2(c.x + 5.0 * d, c.y), pos2(c.x - 6.0 * d, c.y + 7.0)],
        color,
        Stroke::NONE,
    ));
    painter.rect_filled(
        Rect::from_center_size(pos2(c.x + 7.0 * d, c.y), vec2(2.5, 14.0)),
        CornerRadius::same(1),
        color,
    );
}

fn paint_speaker(painter: &egui::Painter, c: Pos2, volume: f64, color: Color32) {
    painter.add(egui::Shape::convex_polygon(
        vec![
            c + vec2(-8.0, -3.0),
            c + vec2(-4.5, -3.0),
            c + vec2(0.5, -7.5),
            c + vec2(0.5, 7.5),
            c + vec2(-4.5, 3.0),
            c + vec2(-8.0, 3.0),
        ],
        color,
        Stroke::NONE,
    ));
    let stroke = Stroke::new(1.6, color);
    if volume <= 0.0 {
        painter.line_segment([c + vec2(3.5, -3.5), c + vec2(9.5, 3.5)], stroke);
        painter.line_segment([c + vec2(3.5, 3.5), c + vec2(9.5, -3.5)], stroke);
        return;
    }
    let waves = if volume > 50.0 { 2 } else { 1 };
    for w in 0..waves {
        let r = 5.0 + 4.0 * w as f32;
        let pts: Vec<Pos2> = (0..=8)
            .map(|i| {
                let a = -0.9 + 1.8 * i as f32 / 8.0;
                c + vec2(1.5 + r * a.cos(), r * a.sin())
            })
            .collect();
        painter.add(egui::Shape::line(pts, stroke));
    }
}

fn paint_plus(painter: &egui::Painter, c: Pos2, r: f32, color: Color32) {
    let s = Stroke::new(2.0, color);
    painter.line_segment([c - vec2(r, 0.0), c + vec2(r, 0.0)], s);
    painter.line_segment([c - vec2(0.0, r), c + vec2(0.0, r)], s);
}

fn paint_note(painter: &egui::Painter, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.8, color);
    painter.circle_filled(c + vec2(-2.5, 4.0), 3.2, color);
    painter.line_segment([c + vec2(0.4, 4.0), c + vec2(0.4, -7.0)], stroke);
    painter.line_segment([c + vec2(0.4, -7.0), c + vec2(5.5, -4.5)], stroke);
}

fn paint_close(painter: &egui::Painter, c: Pos2, color: Color32) {
    let s = Stroke::new(1.8, color);
    painter.line_segment([c + vec2(-5.0, -5.0), c + vec2(5.0, 5.0)], s);
    painter.line_segment([c + vec2(-5.0, 5.0), c + vec2(5.0, -5.0)], s);
}

fn paint_equalizer(painter: &egui::Painter, origin: Pos2, time: f32) {
    for i in 0..3 {
        let phase = time * (5.0 + i as f32 * 1.7) + i as f32 * 1.3;
        let h = 3.0 + 7.0 * (0.5 + 0.5 * phase.sin());
        let x = origin.x + i as f32 * 4.0;
        painter.rect_filled(
            Rect::from_min_max(pos2(x, origin.y + 10.0 - h), pos2(x + 2.5, origin.y + 10.0)),
            CornerRadius::same(1),
            Color32::WHITE,
        );
    }
}

fn paint_search_icon(painter: &egui::Painter, c: Pos2, color: Color32) {
    let stroke = Stroke::new(1.8, color);
    let lens = c + vec2(-1.5, -1.5);
    painter.circle_stroke(lens, 6.0, stroke);
    painter.line_segment([lens + vec2(4.3, 4.3), lens + vec2(8.5, 8.5)], stroke);
}

fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    if h > 0 { format!("{h}:{m:02}:{s:02}") } else { format!("{m}:{s:02}") }
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()), l(a.a(), b.a()))
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

fn print_diagnostics(target: Option<&str>) {
    attach_parent_console();
    println!("Running fast.yt diagnostics (takes about a minute; nothing will play out loud)...");
    let report = diagnose::run(target);
    println!("{report}");
    let saved = std::env::temp_dir().join("fastyt-diagnostics.txt");
    if std::fs::write(&saved, &report).is_ok() {
        println!("Saved to {}", saved.display());
    }
}

/// Release builds on Windows are GUI apps with no console; attach to the terminal that launched
/// `fastyt --diagnose` so the report is visible there.
#[cfg(windows)]
fn attach_parent_console() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
    }
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
    // SAFETY: AttachConsole takes no pointers; failure (e.g. no parent console) is harmless.
    unsafe {
        AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(not(windows))]
fn attach_parent_console() {}

#[cfg(test)]
mod tests {
    use super::{AddTarget, App, Library, Playlist, Video, add_menu, fmt_time, follow_playlist, theme};
    use eframe::egui::{self, Event, Key, Modifiers, RawInput};

    fn key(key: Key) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE }
    }

    fn add_menu_frame(ctx: &egui::Context, name: &mut String, events: Vec<Event>) -> Option<AddTarget> {
        let mut target = None;
        let _ = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| target = add_menu(ui, &[], name));
        target
    }

    #[test]
    fn renaming_keeps_focus_through_the_click_that_started_it() {
        let mut library = Library::default();
        library.playlists.push(Playlist { name: "Mix".into(), videos: Vec::new() });
        let mut app = App::with_library(library, None);
        app.open_playlist(0);
        app.start_rename("Mix".into());

        let ctx = egui::Context::default();
        theme::install(&ctx);
        let mut frame = |events: Vec<Event>| {
            let _ = ctx.run_ui(RawInput { events, ..Default::default() }, |ui| app.playlist_view(ui, 0));
        };
        let elsewhere = egui::pos2(5000.0, 5000.0);
        let press = |pressed| Event::PointerButton {
            pos: elsewhere,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        frame(vec![Event::PointerMoved(elsewhere), press(true), press(false)]);
        frame(vec![Event::Text(" tape".into())]);
        frame(vec![key(Key::Enter)]);

        assert_eq!(app.library.playlists[0].name, "Mix tape");
        assert_eq!(app.renaming, None);
    }

    #[test]
    fn add_menu_creates_the_first_playlist_on_enter() {
        let ctx = egui::Context::default();
        let mut name = String::new();
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![]), None);
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![Event::Text("  ".into())]), None);
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![key(Key::Enter)]), None);
        assert_eq!(name, "  ");
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![]), None);
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![key(Key::Backspace), key(Key::Backspace)]), None);
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![Event::Text("Road trip".into())]), None);
        assert_eq!(name, "Road trip");
        assert_eq!(add_menu_frame(&ctx, &mut name, vec![key(Key::Enter)]), Some(AddTarget::New("Road trip".into())));
        assert_eq!(name, "");
    }

    fn videos(ids: &str) -> Vec<Video> {
        ids.chars().map(|id| Video { id: id.to_string(), ..Default::default() }).collect()
    }

    fn followed(queue: &str, pos: usize, current: &str, playlist: &str) -> (String, usize) {
        let current = Video { id: current.into(), ..Default::default() };
        let (queue, pos) = follow_playlist(&videos(queue), pos, &current, &videos(playlist));
        (queue.iter().map(|v| v.id.as_str()).collect(), pos)
    }

    #[test]
    fn queue_follows_playlist_edits() {
        assert_eq!(followed("abc", 1, "b", "abcd"), ("abcd".into(), 1));
        assert_eq!(followed("abc", 1, "b", "cba"), ("cba".into(), 1));
        assert_eq!(followed("abc", 0, "a", "bc"), ("abc".into(), 0));
        assert_eq!(followed("abc", 0, "a", "c"), ("ac".into(), 0));
        assert_eq!(followed("abcd", 1, "b", "ad"), ("abd".into(), 1));
        assert_eq!(followed("ab", 0, "a", ""), ("a".into(), 0));
    }

    #[test]
    fn formats_times() {
        assert_eq!(fmt_time(0.0), "0:00");
        assert_eq!(fmt_time(65.9), "1:05");
        assert_eq!(fmt_time(3725.0), "1:02:05");
        assert_eq!(fmt_time(-3.0), "0:00");
    }
}
