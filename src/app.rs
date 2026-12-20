//! The window: a start page (host or join) and the meeting (gallery or shared-screen stage,
//! People / Chat panel, call toolbar, status bar), laid out in the Tellus design language.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui::{self, pos2, vec2, Align2, Color32, FontId, Margin, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions};
use serde::{Deserialize, Serialize};

use crate::media::{self, Audio, Mixer, Preview, Shared};
use crate::net::{self, NetEvent, Outgoing, PeerInfo, Session, VideoKind};
use crate::theme::{self, medium_font, Tokens};
use crate::widgets::{self as w, Icon};

// ---------------------------------------------------------------------------------------
// settings

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    name: String,
    dark: bool,
    #[serde(default)]
    #[allow(dead_code)]
    port: u16,
    last_code: String,
}

impl Default for Settings {
    fn default() -> Self {
        let name = std::env::var("USER").map(|u| {
            let mut c = u.chars();
            c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
        });
        Settings { name: name.unwrap_or_default(), dark: true, port: 0, last_code: String::new() }
    }
}

fn settings_path() -> Option<std::path::PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("APPDATA"))?;
    let dir = if cfg!(target_os = "macos") { std::path::Path::new(&home).join("Library/Application Support/CoramMeet") } else { std::path::Path::new(&home).join(".corammeet") };
    Some(dir.join("settings.json"))
}

fn load_settings() -> Settings {
    // the app was called PeerMeet before: take its settings over once
    if let Some(p) = settings_path() {
        let old = p.to_string_lossy().replace("CoramMeet", "PeerMeet").replace(".corammeet", ".peermeet");
        if !p.exists() && std::path::Path::new(&old).exists() {
            let _ = std::fs::create_dir_all(p.parent().unwrap());
            let _ = std::fs::copy(&old, &p);
        }
    }
    settings_path().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save_settings(s: &Settings) {
    if let Some(p) = settings_path() {
        let _ = std::fs::create_dir_all(p.parent().unwrap());
        let _ = std::fs::write(p, serde_json::to_vec_pretty(s).unwrap_or_default());
    }
}

// ---------------------------------------------------------------------------------------
// meeting state

struct Member {
    info: PeerInfo,
    cam: Option<(TextureHandle, [usize; 2], Instant)>,
    screen: Option<(TextureHandle, [usize; 2], Instant)>,
}

struct ChatLine {
    from: Option<u32>,
    name: String,
    text: String,
    at: String,
}

struct LocalShare {
    stop: Arc<AtomicBool>,
    preview: Shared<Preview>,
    seq: u64,
    tex: Option<(TextureHandle, [usize; 2])>,
}

impl Drop for LocalShare {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Call {
    session: Session,
    is_host: bool,
    my_id: Option<u32>,
    my_name: String,
    members: BTreeMap<u32, Member>,
    mixer: Arc<Mixer>,
    audio: Option<Audio>,
    mic_on: Arc<AtomicBool>,
    cam_on: Arc<AtomicBool>,
    cam_stop: Arc<AtomicBool>,
    /// Raised when a receiver needs a keyframe of the camera / the screen.
    key_cam: Arc<AtomicBool>,
    key_screen: Arc<AtomicBool>,
    cam_preview: Shared<Preview>,
    cam_seq: u64,
    my_cam: Option<(TextureHandle, [usize; 2])>,
    share: Option<LocalShare>,
    /// Who is on the stage (the latest to start sharing).
    stage: Option<u32>,
    chat: Vec<ChatLine>,
    chat_input: String,
    unread: usize,
    side_open: bool,
    side_tab: usize,
    started: Instant,
    copied_at: Option<Instant>,
    /// The host's addresses, best first, and the one in the invite code.
    invite: Option<(String, bool)>,
    /// Hosting through Tailscale Funnel, once asked for.
    funnel: Option<net::FunnelState>,
    routes: std::collections::HashMap<u32, net::Route>,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.cam_stop.store(true, Ordering::Relaxed);
    }
}

impl Call {
    fn new(ctx: &egui::Context, rt: &tokio::runtime::Handle, name: String, join: Option<String>) -> anyhow::Result<Call> {
        let mixer = Arc::new(Mixer::default());
        let sink: net::AudioSink = {
            let m = mixer.clone();
            Arc::new(move |from, seq, opus: &[u8]| m.push(from, seq, opus))
        };
        let notify: net::Notify = {
            let c = ctx.clone();
            Arc::new(move || c.request_repaint())
        };
        let (session, is_host) = match &join {
            Some(code) => (net::join(rt, name.clone(), code, net::Reach::Internet, sink, notify.clone())?, false),
            None => (net::host(rt, name.clone(), net::Reach::Internet, sink, notify.clone()), true),
        };
        let mic_on = Arc::new(AtomicBool::new(true));
        let cam_on = Arc::new(AtomicBool::new(true));
        let cam_stop = Arc::new(AtomicBool::new(false));
        let cam_preview: Shared<Preview> = Default::default();
        let key_cam = Arc::new(AtomicBool::new(false));
        let key_screen = Arc::new(AtomicBool::new(false));
        media::spawn_camera(cam_on.clone(), cam_stop.clone(), key_cam.clone(), session.out.clone(), cam_preview.clone(), notify);
        let audio = Some(Audio::start(mixer.clone(), session.out.clone(), mic_on.clone()));
        Ok(Call {
            session,
            is_host,
            my_id: None,
            my_name: name,
            members: BTreeMap::new(),
            mixer,
            audio,
            mic_on,
            cam_on,
            cam_stop,
            key_cam,
            key_screen,
            cam_preview,
            cam_seq: 0,
            my_cam: None,
            share: None,
            stage: None,
            chat: Vec::new(),
            chat_input: String::new(),
            unread: 0,
            side_open: false,
            side_tab: 0,
            started: Instant::now(),
            copied_at: None,
            invite: None,
            funnel: None,
            routes: Default::default(),
        })
    }

    fn mic(&self) -> bool {
        self.mic_on.load(Ordering::Relaxed)
    }
    fn cam(&self) -> bool {
        self.cam_on.load(Ordering::Relaxed)
    }

    fn send_status(&self) {
        let _ = self.session.out.send(Outgoing::Status { mic: self.mic(), cam: self.cam() });
    }

    fn name_of(&self, id: u32) -> String {
        if Some(id) == self.my_id {
            return self.my_name.clone();
        }
        self.members.get(&id).map(|m| m.info.name.clone()).unwrap_or_else(|| format!("Guest {id}"))
    }

    fn system(&mut self, text: String) {
        self.chat.push(ChatLine { from: None, name: String::new(), text, at: clock() });
    }

    /// Applies the network's news. Returns the reason when the meeting is over.
    fn poll(&mut self, ctx: &egui::Context) -> Option<String> {
        while let Ok(e) = self.session.events.try_recv() {
            match e {
                NetEvent::Connected { my_id, peers } => {
                    self.my_id = Some(my_id);
                    for p in peers {
                        if p.id != my_id {
                            if p.sharing {
                                self.stage = Some(p.id);
                            }
                            self.members.insert(p.id, Member { info: p, cam: None, screen: None });
                        }
                    }
                    self.send_status();
                }
                NetEvent::PeerJoined(info) => {
                    self.system(format!("{} joined", info.name));
                    self.members.insert(info.id, Member { info, cam: None, screen: None });
                }
                NetEvent::PeerLeft(id) => {
                    if let Some(m) = self.members.remove(&id) {
                        self.system(format!("{} left", m.info.name));
                    }
                    self.mixer.remove(id);
                    self.routes.remove(&id);
                    if self.stage == Some(id) {
                        self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
                    }
                }
                NetEvent::Frame { from, kind, w, h, rgba } => {
                    let Some(m) = self.members.get_mut(&from) else { continue };
                    let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);
                    let slot = match kind {
                        VideoKind::Camera => &mut m.cam,
                        VideoKind::Screen => {
                            if !m.info.sharing {
                                m.info.sharing = true;
                                self.stage = Some(from);
                            }
                            &mut m.screen
                        }
                    };
                    match slot {
                        Some((tex, size, at)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [w, h];
                            *at = Instant::now();
                        }
                        None => *slot = Some((ctx.load_texture(format!("{kind:?}-{from}"), img, TextureOptions::LINEAR), [w, h], Instant::now())),
                    }
                }
                NetEvent::Chat { from, text } => {
                    let name = self.name_of(from);
                    self.chat.push(ChatLine { from: Some(from), name, text, at: clock() });
                    if !(self.side_open && self.side_tab == 1) {
                        self.unread += 1;
                    }
                }
                NetEvent::Status { from, mic, cam } => {
                    if let Some(m) = self.members.get_mut(&from) {
                        m.info.mic = mic;
                        m.info.cam = cam;
                        if !cam {
                            m.cam = None;
                        }
                    }
                }
                NetEvent::Share { from, on } => {
                    let name = self.name_of(from);
                    if let Some(m) = self.members.get_mut(&from) {
                        m.info.sharing = on;
                        if !on {
                            m.screen = None;
                        }
                    }
                    if on {
                        self.stage = Some(from);
                        // only one share at a time: someone else's share replaces mine
                        if self.share.take().is_some() {
                            let _ = self.session.out.send(Outgoing::Share(false));
                            self.system(format!("Your share stopped: {name} started sharing"));
                        }
                    } else if self.stage == Some(from) {
                        self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
                    }
                }
                NetEvent::Invite { code, online } => self.invite = Some((code, online)),
                NetEvent::Funnel(state) => self.funnel = Some(state),
                NetEvent::KeyframeRequest(kind) => match kind {
                    VideoKind::Camera => self.key_cam.store(true, Ordering::Relaxed),
                    VideoKind::Screen => self.key_screen.store(true, Ordering::Relaxed),
                },
                NetEvent::Route { id, route } => {
                    self.routes.insert(id, route);
                }
                NetEvent::Disconnected(why) => return Some(why),
            }
        }
        // local pictures
        {
            let p = self.cam_preview.lock().unwrap();
            match &p.pic {
                Some(pic) if pic.seq != self.cam_seq => {
                    self.cam_seq = pic.seq;
                    let img = egui::ColorImage::from_rgba_unmultiplied([pic.w, pic.h], &pic.rgba);
                    match &mut self.my_cam {
                        Some((tex, size)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [pic.w, pic.h];
                        }
                        None => self.my_cam = Some((ctx.load_texture("my-cam", img, TextureOptions::LINEAR), [pic.w, pic.h])),
                    }
                }
                None => self.my_cam = None,
                _ => {}
            }
        }
        if let Some(s) = &mut self.share {
            let p = s.preview.lock().unwrap();
            if let Some(pic) = &p.pic {
                if pic.seq != s.seq {
                    s.seq = pic.seq;
                    let img = egui::ColorImage::from_rgba_unmultiplied([pic.w, pic.h], &pic.rgba);
                    match &mut s.tex {
                        Some((tex, size)) => {
                            tex.set(img, TextureOptions::LINEAR);
                            *size = [pic.w, pic.h];
                        }
                        None => s.tex = Some((ctx.load_texture("my-screen", img, TextureOptions::LINEAR), [pic.w, pic.h])),
                    }
                }
            }
        }
        None
    }

    fn start_share(&mut self, ctx: &egui::Context, index: usize) {
        let stop = Arc::new(AtomicBool::new(false));
        let preview: Shared<Preview> = Default::default();
        let notify: Arc<dyn Fn() + Send + Sync> = {
            let c = ctx.clone();
            Arc::new(move || c.request_repaint())
        };
        self.key_screen.store(false, Ordering::Relaxed);
        media::spawn_screen(index, stop.clone(), self.key_screen.clone(), self.session.out.clone(), preview.clone(), notify);
        self.share = Some(LocalShare { stop, preview, seq: 0, tex: None });
        let _ = self.session.out.send(Outgoing::Share(true));
        self.stage = self.my_id;
    }

    fn stop_share(&mut self) {
        if self.share.take().is_some() {
            let _ = self.session.out.send(Outgoing::Share(false));
            self.stage = self.members.values().find(|m| m.info.sharing).map(|m| m.info.id);
        }
    }

    fn send_chat(&mut self) {
        let text = self.chat_input.trim().to_string();
        if text.is_empty() {
            return;
        }
        let _ = self.session.out.send(Outgoing::Chat(text.clone()));
        self.chat.push(ChatLine { from: self.my_id, name: self.my_name.clone(), text, at: clock() });
        self.chat_input.clear();
    }
}

fn clock() -> String {
    let s = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    // local offset is not in std; show the time since midnight UTC adjusted by TZ_OFFSET_MIN if set
    let off = std::env::var("TZ_OFFSET_MIN").ok().and_then(|v| v.parse::<i64>().ok()).unwrap_or_else(local_offset_min);
    let m = ((s as i64 / 60 + off).rem_euclid(1440)) as u32;
    format!("{:02}:{:02}", m / 60, m % 60)
}

/// The local UTC offset in minutes, from `date +%z` once.
fn local_offset_min() -> i64 {
    static OFF: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| {
        let out = std::process::Command::new("date").arg("+%z").output().ok();
        let s = out.map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
        if s.len() == 5 {
            let sign = if s.starts_with('-') { -1 } else { 1 };
            let h: i64 = s[1..3].parse().unwrap_or(0);
            let m: i64 = s[3..5].parse().unwrap_or(0);
            sign * (h * 60 + m)
        } else {
            0
        }
    })
}

// ---------------------------------------------------------------------------------------
// the app

pub struct App {
    rt: tokio::runtime::Runtime,
    shot: Option<Shot>,
    settings: Settings,
    call: Option<Call>,
    notice: Option<String>,
    screens: Vec<media::Screen>,
}

impl App {
    pub fn new(cc: &eframe::CreationContext) -> Self {
        theme::install_fonts(&cc.egui_ctx);
        w::install_icons(&cc.egui_ctx);
        let settings = load_settings();
        theme::apply(&cc.egui_ctx, if settings.dark { Tokens::DARK } else { Tokens::LIGHT });
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build().expect("tokio runtime");
        let shot = Shot::from_env();
        App { rt, shot, settings, call: None, notice: None, screens: Vec::new() }
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.settings.dark = !self.settings.dark;
        theme::apply(ctx, if self.settings.dark { Tokens::DARK } else { Tokens::LIGHT });
        save_settings(&self.settings);
    }

    fn start(&mut self, ctx: &egui::Context, join: Option<String>) {
        let name = self.settings.name.trim().to_string();
        if name.is_empty() {
            self.notice = Some("Type your name first: the others see it on your tile.".into());
            return;
        }
        if let Some(c) = &join {
            self.settings.last_code = c.trim().to_string();
        }
        save_settings(&self.settings);
        match Call::new(ctx, self.rt.handle(), name, join) {
            Ok(c) => {
                self.notice = None;
                self.call = Some(c);
            }
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }

    // -----------------------------------------------------------------------------------
    // start page

    fn home(&mut self, ctx: &egui::Context) {
        let t = Tokens::get(ctx);
        let rail = egui::Frame::NONE.fill(t.chrome).inner_margin(Margin { left: 16, right: 16, top: 28, bottom: 20 }).stroke(Stroke::new(1.0_f32, t.separator));
        egui::SidePanel::left("rail").exact_width(248.0).resizable(false).frame(rail).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.add_space(6.0);
                let (r, _) = ui.allocate_exact_size(vec2(38.0, 38.0), Sense::hover());
                w::logo(ui.painter(), r, &t);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    ui.label(RichText::new("CoramMeet").font(medium_font(18.0)));
                    ui.label(RichText::new("Peer-to-peer meetings").size(12.0).color(t.text_dim));
                });
            });
            ui.add_space(24.0);
            rail_row(ui, Icon::Users, "Home", true);
            let (icon, label) = if t.dark { (Icon::Sun, "Light theme") } else { (Icon::Moon, "Dark theme") };
            if rail_row(ui, icon, label, false).clicked() {
                self.toggle_theme(ctx);
            }
            ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                ui.label(RichText::new(format!("Version {}", env!("CARGO_PKG_VERSION"))).size(12.0).color(t.text_faint));
                ui.add_space(6.0);
                ui.label(RichText::new("No server: the host's computer is the meeting.").size(12.0).color(t.text_faint));
            });
        });

        let page = egui::Frame::NONE.fill(t.field).inner_margin(Margin { left: 56, right: 56, top: 40, bottom: 24 });
        egui::CentralPanel::default().frame(page).show(ctx, |ui| {
            egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                let visible = ui.available_width().clamp(320.0, 980.0);
                ui.set_max_width(visible);
                ui.label(RichText::new("Start a meeting").font(medium_font(26.0)));
                ui.add_space(4.0);
                ui.label(RichText::new("Video, voice, screen sharing and chat, straight between computers.").color(t.text_dim));
                ui.add_space(20.0);

                ui.label(RichText::new("Your name").color(t.text_dim));
                ui.add_space(2.0);
                let r = ui.add(egui::TextEdit::singleline(&mut self.settings.name).hint_text("How the others see you").desired_width(320.0).margin(Margin::symmetric(10, 8)));
                if r.lost_focus() {
                    save_settings(&self.settings);
                }
                ui.add_space(22.0);

                let gap = 18.0;
                let cw = ((visible - gap) / 2.0).clamp(260.0, 470.0);
                let mut host = false;
                let mut join = false;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = gap;
                    // host
                    card(ui, cw, |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(cw, cw * 0.42), Sense::hover());
                        thumb_host(ui.painter(), r, &t);
                        egui::Frame::NONE.inner_margin(Margin { left: 16, right: 16, top: 14, bottom: 16 }).show(ui, |ui| {
                            ui.label(RichText::new("Host a meeting").font(medium_font(15.0)));
                            ui.label(RichText::new("Your computer is the meeting room. Send the code to the others: it works from anywhere, behind any router.").size(12.5).color(t.text_dim));
                            ui.add_space(12.0);
                            if ui.add(w::primary_button("Start meeting", t.accent).min_size(vec2(ui.available_width(), 38.0))).clicked() {
                                host = true;
                            }
                        });
                    });
                    // join
                    card(ui, cw, |ui| {
                        let (r, _) = ui.allocate_exact_size(vec2(cw, cw * 0.42), Sense::hover());
                        thumb_join(ui.painter(), r, &t);
                        egui::Frame::NONE.inner_margin(Margin { left: 16, right: 16, top: 14, bottom: 16 }).show(ui, |ui| {
                            ui.label(RichText::new("Join a meeting").font(medium_font(15.0)));
                            ui.label(RichText::new("Paste the code the host gave you.").size(12.5).color(t.text_dim));
                            ui.add_space(10.0);
                            let r = ui.add(egui::TextEdit::singleline(&mut self.settings.last_code).hint_text("ae58ff88…  (64 letters and digits)").font(FontId::monospace(12.5)).desired_width(ui.available_width()).margin(Margin::symmetric(8, 7)));
                            if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                join = true;
                            }
                            ui.add_space(12.0);
                            let ok = !self.settings.last_code.trim().is_empty();
                            if ui.add_enabled(ok, w::secondary_button("Join").min_size(vec2(ui.available_width(), 38.0))).clicked() {
                                join = true;
                            }
                        });
                    });
                });
                if host {
                    self.start(ctx, None);
                }
                if join {
                    let code = self.settings.last_code.clone();
                    self.start(ctx, Some(code));
                }
                if let Some(n) = &self.notice {
                    ui.add_space(16.0);
                    ui.allocate_ui(vec2(cw * 2.0 + gap, 0.0), |ui| w::warn_box(ui, n));
                }

                ui.add_space(30.0);
                w::section_help(
                    ui,
                    "How it works",
                    "Video is VP9 and voice is Opus with WebRTC's NetEq jitter buffer (the media pipeline of videocall-rs). The meeting code is the host's public key. The app finds the host on the internet by that key, punches through both routers and connects straight to it, the way Tailscale does, built in. Where no direct path exists (some company and campus networks), the traffic goes through a public relay instead, still encrypted end to end, so the relay cannot see or hear the meeting. The host passes each person's video, voice and screen on to the others. Nothing is recorded and no account is needed.",
                );
                ui.add_space(6.0);
                for (k, v) in [
                    ("Anywhere", "Same Wi-Fi or across the world: send the code, nothing to set up."),
                    ("Connection", "Direct when the networks allow it, else relayed: People shows which."),
                    ("Size", "Best for up to about 8 people: the host's upload carries everyone's video."),
                    ("Sound", "Use headphones: there is no echo cancellation."),
                ] {
                    ui.horizontal(|ui| {
                        ui.add_sized([140.0, 20.0], egui::Label::new(RichText::new(k).color(t.text_dim)));
                        ui.label(v);
                    });
                }
            });
        });
    }

    // -----------------------------------------------------------------------------------
    // meeting

    fn meeting(&mut self, ctx: &egui::Context) {
        let t = Tokens::get(ctx);
        let Some(call) = self.call.as_mut() else { return };
        if let Some(why) = call.poll(ctx) {
            self.call = None;
            self.notice = Some(if why.is_empty() { "The meeting ended.".into() } else { why });
            return;
        }
        let mut leave = false;
        let mut toggle_theme = false;

        // top bar
        egui::TopBottomPanel::top("top").exact_height(52.0).frame(w::dock_frame(ctx)).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                let (r, _) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::hover());
                w::logo(ui.painter(), r, &t);
                ui.label(RichText::new("CoramMeet").font(medium_font(15.0)));
                ui.add_space(6.0);
                if call.is_host {
                    w::chip(ui, "Host", t.accent_text);
                } else {
                    w::chip(ui, "Guest", t.tools.water);
                }
                let e = call.started.elapsed().as_secs();
                ui.label(RichText::new(format!("{:02}:{:02}", e / 60, e % 60)).font(FontId::monospace(12.0)).color(t.text_dim));
                if call.is_host {
                    ui.add_space(16.0);
                    ui.label(RichText::new("Invite code").color(t.text_dim));
                }
                if let (true, Some((code, online))) = (call.is_host, call.invite.clone()) {
                    let short = if code.len() > 24 { format!("{}…{}", &code[..12], &code[code.len() - 6..]) } else { code.clone() };
                    w::status_cell(ui, &short).on_hover_text(format!("{code}\n\nSend this to the people you want in the meeting."));
                    let mut share_via_tailscale = false;
                    match (&call.funnel, online) {
                        (Some(net::FunnelState::Active), _) => {
                            w::chip(ui, "Works anywhere · via Tailscale", t.ok);
                            w::help_button(ui, "Via Tailscale Funnel", "This network blocks CoramMeet's public relays, so the meeting runs its own relay on this computer and Tailscale Funnel publishes it on the internet. Guests join with the code as usual and install nothing; only this computer needs Tailscale.\n\nThe meeting stays end-to-end encrypted: Tailscale and the relay carry only ciphertext. Funnel has a bandwidth limit, so with many cameras on the picture may drop in quality; where the networks allow it, guests switch to a direct connection on their own (People shows Direct or Relayed).");
                        }
                        (_, true) => w::chip(ui, "Works anywhere", t.ok),
                        (Some(net::FunnelState::Starting), false) => {
                            ui.spinner();
                            ui.label(RichText::new("Opening Tailscale Funnel…").size(12.0).color(t.text_dim));
                        }
                        (state, false) => {
                            w::chip(ui, "Same network only", t.warn);
                            w::help_button(ui, "Same network only", "CoramMeet could not reach its relay servers, so this code carries your computer's own addresses: people on the same network can join, people elsewhere cannot.\n\nThe usual cause is a firewall that inspects encrypted traffic (common on campus and company networks). Two ways out:\n• Share through Tailscale: this computer publishes the meeting with Tailscale Funnel; guests install nothing (only you need Tailscale, with Funnel turned on for your tailnet).\n• Ask IT to exempt *.iroh.link from TLS inspection, or for their inspection certificate to install on this computer.");
                            match state {
                                Some(net::FunnelState::Failed(crate::funnel::Problem::NeedsEnable(url))) => {
                                    ui.label(RichText::new("Funnel is off for your tailnet").size(12.0).color(t.warn));
                                    if ui.add(w::secondary_button("Turn on Funnel").min_size(vec2(0.0, 28.0))).on_hover_text("Opens the Tailscale admin page that allows Funnel (one time)").clicked() {
                                        open_url(url);
                                    }
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                Some(net::FunnelState::Failed(crate::funnel::Problem::NotInstalled)) => {
                                    ui.label(RichText::new("Tailscale is not installed").size(12.0).color(t.warn));
                                    if ui.add(w::secondary_button("Get Tailscale").min_size(vec2(0.0, 28.0))).on_hover_text("Only the host needs it").clicked() {
                                        open_url("https://tailscale.com/download");
                                    }
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                Some(net::FunnelState::Failed(crate::funnel::Problem::Other(msg))) => {
                                    ui.label(RichText::new("Tailscale: could not start").size(12.0).color(t.warn)).on_hover_text(msg);
                                    if ui.add(w::secondary_button("Try again").min_size(vec2(0.0, 28.0))).on_hover_text(msg.clone()).clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                                _ => {
                                    if ui.add(w::secondary_button("Share through Tailscale").min_size(vec2(0.0, 28.0))).on_hover_text("Lets people outside this network join: this computer publishes the meeting with Tailscale Funnel. Guests install nothing.").clicked() {
                                        share_via_tailscale = true;
                                    }
                                }
                            }
                        }
                    }
                    if share_via_tailscale {
                        let _ = call.session.out.send(Outgoing::ShareViaTailscale);
                    }
                    let copied = call.copied_at.is_some_and(|t| t.elapsed() < Duration::from_secs(2));
                    if w::icon_button(ui, Icon::Copy, "Copy the invite code", copied).clicked() {
                        ctx.copy_text(code);
                        call.copied_at = Some(Instant::now());
                    }
                    if copied {
                        ui.label(RichText::new("Copied").size(12.0).color(t.ok));
                    }
                } else if call.is_host {
                    ui.spinner();
                    ui.label(RichText::new("Getting your code…").size(12.0).color(t.text_dim));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let (icon, tip) = if t.dark { (Icon::Sun, "Light theme") } else { (Icon::Moon, "Dark theme") };
                    if w::icon_button(ui, icon, tip, false).clicked() {
                        toggle_theme = true;
                    }
                });
            });
        });

        // status bar
        egui::TopBottomPanel::bottom("status").exact_height(28.0).frame(egui::Frame::NONE.fill(t.dock).inner_margin(Margin::symmetric(12, 4)).stroke(Stroke::new(1.0_f32, t.separator))).show(ctx, |ui| {
            ui.horizontal_centered(|ui| {
                match call.my_id {
                    Some(_) if call.is_host => w::status_dot(ui, t.ok, "Hosting · end-to-end encrypted"),
                    Some(_) => match call.routes.get(&net::HOST_ID) {
                        Some(net::Route::Direct { rtt_ms }) => w::status_dot(ui, t.ok, format!("Connected direct to the host · {rtt_ms} ms · encrypted")),
                        Some(net::Route::Relayed { rtt_ms }) => w::status_dot(ui, t.warn, format!("Connected through the relay · {rtt_ms} ms · encrypted (looking for a direct path)")),
                        None => w::status_dot(ui, t.ok, "Connected to the host · encrypted"),
                    },
                    None => w::status_dot(ui, t.warn, "Connecting…"),
                }
                ui.add_space(10.0);
                let n = call.members.len() + 1;
                ui.label(RichText::new(format!("{n} in the meeting")).size(12.0).color(t.text_dim));
                if let Some(a) = &call.audio {
                    ui.add_space(10.0);
                    ui.label(RichText::new(format!("Mic: {}  ·  Speaker: {}", a.input_name, a.output_name)).size(12.0).color(t.text_faint));
                    for p in &a.problems {
                        ui.label(RichText::new(p).size(12.0).color(t.warn));
                    }
                }
                let note = call.cam_preview.lock().unwrap().note.clone();
                if !note.is_empty() {
                    ui.label(RichText::new(note).size(12.0).color(t.warn));
                }
                if let Some(s) = &call.share {
                    let note = s.preview.lock().unwrap().note.clone();
                    if !note.is_empty() {
                        ui.label(RichText::new(note).size(12.0).color(t.warn));
                    }
                }
            });
        });

        // side panel: People | Chat
        if call.side_open {
            egui::SidePanel::right("side").exact_width(352.0).resizable(false).frame(w::panel_frame(ctx, 16)).show(ctx, |ui| {
                let labels = [format!("People  {}", call.members.len() + 1), if call.unread > 0 { format!("Chat  {}", call.unread) } else { "Chat".into() }];
                w::segmented(ui, &[labels[0].as_str(), labels[1].as_str()], &mut call.side_tab);
                if call.side_tab == 1 {
                    call.unread = 0;
                }
                ui.add_space(10.0);
                if call.side_tab == 0 {
                    people(ui, call, &t);
                } else {
                    chat(ui, call, &t);
                }
            });
        }

        // stage / gallery
        let speaking = call.mixer.speaking();
        egui::CentralPanel::default().frame(egui::Frame::NONE.fill(t.canvas).inner_margin(16)).show(ctx, |ui| {
            let area = ui.available_rect_before_wrap();
            let toolbar_room = 84.0;
            let view = Rect::from_min_max(area.min, pos2(area.right(), area.bottom() - toolbar_room));
            let tiles = tile_list(call);
            if let Some(sharer) = call.stage {
                let strip_w = (view.width() * 0.2).clamp(180.0, 260.0);
                let stage = Rect::from_min_max(view.min, pos2(view.right() - strip_w - 12.0, view.bottom()));
                stage_view(ui, call, sharer, stage, &t);
                let strip = Rect::from_min_max(pos2(stage.right() + 12.0, view.top()), view.max);
                let th = (strip.width() * 9.0 / 16.0).min((strip.height() - 10.0 * (tiles.len().saturating_sub(1)) as f32) / tiles.len().max(1) as f32);
                for (i, tile) in tiles.iter().enumerate() {
                    let r = Rect::from_min_size(pos2(strip.left(), strip.top() + i as f32 * (th + 10.0)), vec2(strip.width(), th));
                    if r.bottom() > strip.bottom() + 1.0 {
                        break;
                    }
                    video_tile(ui, r, tile, speaking.contains(&tile.id), &t);
                }
            } else {
                for (tile, r) in tiles.iter().zip(grid(view, tiles.len(), 12.0)) {
                    video_tile(ui, r, tile, speaking.contains(&tile.id), &t);
                }
            }
        });

        // the call toolbar, floating at the bottom centre
        egui::Area::new(egui::Id::new("call_toolbar")).anchor(Align2::CENTER_BOTTOM, vec2(-if call.side_open { 176.0 } else { 0.0 }, -40.0)).show(ctx, |ui| {
            w::float_frame(ctx).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let mic = call.mic();
                    let lvl = call.audio.as_ref().map(|a| f32::from_bits(a.mic_level.load(Ordering::Relaxed))).unwrap_or(0.0);
                    let r = w::call_button(ui, if mic { Icon::Mic } else { Icon::MicOff }, if mic { "Mute" } else { "Unmute" }, !mic, false, 0);
                    if mic {
                        // a level bar under the mic icon
                        let bar = Rect::from_min_size(pos2(r.rect.center().x - 12.0, r.rect.top() + 33.0), vec2(24.0 * (lvl * 3.0).min(1.0), 2.0));
                        ui.painter().rect_filled(bar, 1.0, t.ok);
                    }
                    if r.clicked() || (ui.input(|i| i.key_pressed(egui::Key::M) && i.modifiers.command && i.modifiers.shift)) {
                        call.mic_on.store(!mic, Ordering::Relaxed);
                        call.send_status();
                    }
                    let r = r.on_hover_text(format!("{} the microphone ({}Shift+M)", if mic { "Mute" } else { "Unmute" }, if cfg!(target_os = "macos") { "⌘" } else { "Ctrl+" }));
                    let _ = r;
                    let cam = call.cam();
                    if w::call_button(ui, if cam { Icon::Video } else { Icon::VideoOff }, if cam { "Stop video" } else { "Start video" }, !cam, false, 0).clicked() {
                        call.cam_on.store(!cam, Ordering::Relaxed);
                        call.send_status();
                    }
                    w::strip_divider(ui, 54.0);
                    let sharing = call.share.is_some();
                    let r = w::call_button(ui, Icon::Share, if sharing { "Stop share" } else { "Share screen" }, false, sharing, 0);
                    let popup = egui::Id::new("screen_picker");
                    if r.clicked() {
                        if sharing {
                            call.stop_share();
                        } else {
                            self.screens = media::screens();
                            if self.screens.len() == 1 {
                                call.start_share(ctx, 0);
                            } else {
                                ui.memory_mut(|m| m.toggle_popup(popup));
                            }
                        }
                    }
                    let mut pick = None;
                    egui::popup::popup_above_or_below_widget(ui, popup, &r, egui::AboveOrBelow::Above, egui::PopupCloseBehavior::CloseOnClickOutside, |ui| {
                        ui.set_min_width(280.0);
                        ui.label(RichText::new("Share a screen").font(medium_font(13.0)));
                        ui.add_space(4.0);
                        if self.screens.is_empty() {
                            ui.label(RichText::new("No screen found. On macOS, allow Screen Recording for this app in System Settings › Privacy & Security, then restart it.").color(t.warn));
                        }
                        for s in &self.screens {
                            if ui.add(egui::Button::new(&s.label).min_size(vec2(ui.available_width(), 32.0))).clicked() {
                                pick = Some(s.index);
                                ui.memory_mut(|m| m.close_popup());
                            }
                        }
                    });
                    if let Some(i) = pick {
                        call.start_share(ctx, i);
                    }
                    w::strip_divider(ui, 54.0);
                    let people_on = call.side_open && call.side_tab == 0;
                    if w::call_button(ui, Icon::Users, "People", false, people_on, 0).clicked() {
                        call.side_open = !people_on;
                        call.side_tab = 0;
                    }
                    let chat_on = call.side_open && call.side_tab == 1;
                    if w::call_button(ui, Icon::Chat, "Chat", false, chat_on, call.unread).clicked() {
                        call.side_open = !chat_on;
                        call.side_tab = 1;
                        call.unread = 0;
                    }
                    w::strip_divider(ui, 54.0);
                    ui.add_space(4.0);
                    ui.vertical(|ui| {
                        ui.add_space(7.0);
                        if w::leave_button(ui, if call.is_host { "End meeting" } else { "Leave" }).on_hover_text(if call.is_host { "Ends the meeting for everyone: it runs on your computer" } else { "Leave the meeting" }).clicked() {
                            leave = true;
                        }
                    });
                    ui.add_space(4.0);
                });
            });
        });

        // the speaking indicator and frame timeouts need a steady redraw
        ctx.request_repaint_after(Duration::from_millis(150));
        if toggle_theme {
            self.toggle_theme(ctx);
        }
        if leave {
            self.call = None;
            self.notice = None;
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.shot.is_some() {
            self.shot_step(ctx);
        }
        if self.call.is_some() {
            self.meeting(ctx);
        } else {
            self.home(ctx);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // leave cleanly so the others see us go at once
        self.call = None;
        std::thread::sleep(Duration::from_millis(150));
    }
}

// ---------------------------------------------------------------------------------------
// pieces of the meeting view

struct Tile<'a> {
    id: u32,
    name: String,
    me: bool,
    mic: bool,
    tex: Option<(&'a TextureHandle, [usize; 2])>,
}

fn tile_list(call: &Call) -> Vec<Tile<'_>> {
    let mut v = Vec::new();
    let my_id = call.my_id.unwrap_or(u32::MAX);
    v.push(Tile { id: my_id, name: call.my_name.clone(), me: true, mic: call.mic(), tex: if call.cam() { call.my_cam.as_ref().map(|(t, s)| (t, *s)) } else { None } });
    for m in call.members.values() {
        let fresh = m.cam.as_ref().filter(|(_, _, at)| m.info.cam && at.elapsed() < Duration::from_secs(3));
        v.push(Tile { id: m.info.id, name: m.info.name.clone(), me: false, mic: m.info.mic, tex: fresh.map(|(t, s, _)| (t, *s)) });
    }
    v
}

/// Tile rects of aspect 16:9 for `n` tiles, as large as fit, centred in `area`.
fn grid(area: Rect, n: usize, gap: f32) -> Vec<Rect> {
    if n == 0 {
        return Vec::new();
    }
    let mut best = (0.0f32, 1usize);
    for cols in 1..=n {
        let rows = n.div_ceil(cols);
        let tw = ((area.width() - gap * (cols - 1) as f32) / cols as f32).min((area.height() - gap * (rows - 1) as f32) / rows as f32 * 16.0 / 9.0);
        if tw > best.0 {
            best = (tw, cols);
        }
    }
    let (tw, cols) = best;
    let th = tw * 9.0 / 16.0;
    let rows = n.div_ceil(cols);
    let total_h = rows as f32 * th + (rows - 1) as f32 * gap;
    let mut out = Vec::new();
    for r in 0..rows {
        let in_row = if r == rows - 1 { n - r * cols } else { cols };
        let row_w = in_row as f32 * tw + (in_row - 1) as f32 * gap;
        let x0 = area.center().x - row_w / 2.0;
        let y = area.center().y - total_h / 2.0 + r as f32 * (th + gap);
        for c in 0..in_row {
            out.push(Rect::from_min_size(pos2(x0 + c as f32 * (tw + gap), y), vec2(tw, th)));
        }
    }
    out
}

fn video_tile(ui: &egui::Ui, r: Rect, tile: &Tile, speaking: bool, t: &Tokens) {
    let p = ui.painter_at(r.expand(3.0));
    let dark_bg = if t.dark { Color32::from_rgb(38, 40, 46) } else { Color32::from_rgb(52, 56, 64) };
    p.rect_filled(r, 10.0, dark_bg);
    match tile.tex {
        Some((tex, [iw, ih])) => {
            let uv = w::cover_uv(r, iw as f32, ih as f32);
            p.add(egui::epaint::RectShape::filled(r, 10.0, Color32::WHITE).with_texture(tex.id(), uv));
        }
        None => {
            let rad = (r.height() * 0.2).clamp(16.0, 56.0);
            w::avatar(&p, r.center() - vec2(0.0, 6.0), rad, tile.id, &tile.name);
        }
    }
    // name pill, bottom-left
    let label = if tile.me { format!("{} (you)", tile.name) } else { tile.name.clone() };
    let font = FontId::proportional(12.0);
    let tw = ui.fonts(|f| f.layout_no_wrap(label.clone(), font.clone(), Color32::WHITE).size().x);
    let mic_w = if tile.mic { 0.0 } else { 18.0 };
    let pill = Rect::from_min_size(pos2(r.left() + 8.0, r.bottom() - 30.0), vec2((tw + 16.0 + mic_w).min(r.width() - 16.0), 22.0));
    p.rect_filled(pill, 6.0, Color32::from_black_alpha(150));
    if !tile.mic {
        w::paint_icon(ui, Icon::MicOff, Rect::from_center_size(pos2(pill.left() + 13.0, pill.center().y), egui::Vec2::splat(13.0)), Color32::from_rgb(240, 138, 126));
    }
    p.with_clip_rect(pill.shrink(2.0)).text(pos2(pill.left() + 8.0 + mic_w, pill.center().y), Align2::LEFT_CENTER, label, font, Color32::WHITE);
    if speaking {
        p.rect_stroke(r, 10.0, Stroke::new(3.0_f32, t.ok), egui::StrokeKind::Inside);
    }
}

fn stage_view(ui: &egui::Ui, call: &Call, sharer: u32, r: Rect, t: &Tokens) {
    let p = ui.painter_at(r);
    p.rect_filled(r, 10.0, if t.dark { Color32::from_rgb(20, 21, 24) } else { Color32::from_rgb(40, 43, 50) });
    let mine = Some(sharer) == call.my_id;
    let tex = if mine { call.share.as_ref().and_then(|s| s.tex.as_ref().map(|(t, s)| (t, *s))) } else { call.members.get(&sharer).and_then(|m| m.screen.as_ref().map(|(t, s, _)| (t, *s))) };
    match tex {
        Some((tex, [iw, ih])) => {
            let ir = w::contain(r.shrink(4.0), iw as f32, ih as f32);
            p.image(tex.id(), ir, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
        }
        None => {
            p.text(r.center(), Align2::CENTER_CENTER, "Waiting for the first picture of the screen…", FontId::proportional(14.0), Color32::from_gray(190));
        }
    }
    // who is sharing, top centre (the design language's status pill)
    let text = if mine { "You are sharing your screen".to_string() } else { format!("{} is sharing their screen", call.name_of(sharer)) };
    let font = medium_font(12.5);
    let tw = ui.fonts(|f| f.layout_no_wrap(text.clone(), font.clone(), Color32::WHITE).size().x);
    let pill = Rect::from_center_size(pos2(r.center().x, r.top() + 22.0), vec2(tw + 36.0, 28.0));
    p.rect_filled(pill, 14.0, if mine { t.ok.gamma_multiply(0.9) } else { Color32::from_black_alpha(170) });
    p.circle_filled(pos2(pill.left() + 14.0, pill.center().y), 4.0, if mine { Color32::WHITE } else { t.ok });
    p.text(pos2(pill.left() + 24.0, pill.center().y), Align2::LEFT_CENTER, text, font, Color32::WHITE);
}

fn people(ui: &mut egui::Ui, call: &Call, t: &Tokens) {
    let mut rows: Vec<(u32, String, bool, bool, bool, bool)> = Vec::new();
    let my_id = call.my_id.unwrap_or(u32::MAX);
    rows.push((my_id, call.my_name.clone(), call.mic(), call.cam(), call.share.is_some(), true));
    for m in call.members.values() {
        rows.push((m.info.id, m.info.name.clone(), m.info.mic, m.info.cam, m.info.sharing, false));
    }
    egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
        for (id, name, mic, cam, sharing, me) in rows {
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
            let p = ui.painter();
            if resp.hovered() {
                p.rect_filled(r, 7.0, t.hover);
            }
            w::avatar(p, pos2(r.left() + 20.0, r.center().y), 14.0, id, &name);
            let mut title = name.clone();
            if me {
                title.push_str(" (you)");
            }
            // the route this computer has to that person (the host sees each guest's; a guest the host's)
            let route = if me { None } else { call.routes.get(&id).copied() };
            let ty = if route.is_some() { r.center().y - 8.0 } else { r.center().y };
            let tr = p.text(pos2(r.left() + 44.0, ty), Align2::LEFT_CENTER, &title, medium_font(13.0), t.text);
            let role = if id == net::HOST_ID { "Host" } else { "" };
            if !role.is_empty() {
                p.text(pos2(tr.right() + 8.0, ty), Align2::LEFT_CENTER, role, FontId::proportional(11.5), t.accent_text);
            }
            if let Some(route) = route {
                let (text, col) = match route {
                    net::Route::Direct { rtt_ms } => (format!("Direct · {rtt_ms} ms"), t.ok),
                    net::Route::Relayed { rtt_ms } => (format!("Relayed · {rtt_ms} ms"), t.warn),
                };
                p.text(pos2(r.left() + 44.0, r.center().y + 9.0), Align2::LEFT_CENTER, text, FontId::proportional(11.5), col);
            }
            let mut x = r.right() - 16.0;
            for (on, icon_on, icon_off) in [(cam, Icon::Video, Icon::VideoOff), (mic, Icon::Mic, Icon::MicOff)] {
                let c = pos2(x, r.center().y);
                w::paint_icon(ui, if on { icon_on } else { icon_off }, Rect::from_center_size(c, egui::Vec2::splat(16.0)), if on { t.text_dim } else { t.error });
                x -= 26.0;
            }
            if sharing {
                w::paint_icon(ui, Icon::Share, Rect::from_center_size(pos2(x, r.center().y), egui::Vec2::splat(16.0)), t.ok);
            }
        }
    });
}

fn chat(ui: &mut egui::Ui, call: &mut Call, t: &Tokens) {
    let input_h = 48.0;
    let list_h = (ui.available_height() - input_h).max(60.0);
    egui::ScrollArea::vertical().max_height(list_h).auto_shrink([false, false]).stick_to_bottom(true).show(ui, |ui| {
        if call.chat.is_empty() {
            ui.add_space(8.0);
            ui.label(RichText::new("Messages go to everyone in the meeting.").color(t.text_faint));
        }
        let mut last: Option<Option<u32>> = None;
        for line in &call.chat {
            match line.from {
                None => {
                    ui.add_space(4.0);
                    ui.label(RichText::new(format!("{}  ·  {}", line.text, line.at)).size(11.5).color(t.text_faint));
                    last = None;
                }
                Some(from) => {
                    let mine = Some(from) == call.my_id;
                    if last != Some(Some(from)) {
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(if mine { "You".to_string() } else { line.name.clone() }).font(medium_font(12.5)).color(if mine { t.accent_text } else { w::person_colour(from) }));
                            ui.label(RichText::new(&line.at).font(FontId::monospace(11.0)).color(t.text_faint));
                        });
                    }
                    egui::Frame::NONE.fill(if mine { t.accent_soft } else { t.card }).corner_radius(8).inner_margin(Margin::symmetric(10, 6)).show(ui, |ui| {
                        ui.set_max_width(ui.available_width() - 20.0);
                        ui.add(egui::Label::new(RichText::new(&line.text)).wrap());
                    });
                    last = Some(Some(from));
                }
            }
        }
    });
    ui.add_space(8.0);
    w::hairline(ui);
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        let r = ui.add(egui::TextEdit::singleline(&mut call.chat_input).hint_text("Message everyone").desired_width(ui.available_width() - 40.0).margin(Margin::symmetric(10, 7)));
        let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if w::icon_button(ui, Icon::Send, "Send", false).clicked() || enter {
            call.send_chat();
            r.request_focus();
        }
    });
}

// ---------------------------------------------------------------------------------------
// start page pieces

fn rail_row(ui: &mut egui::Ui, icon: Icon, label: &str, on: bool) -> egui::Response {
    let t = w::tokens(ui);
    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
    let fill = if on { t.accent_soft } else if resp.hovered() { t.hover } else { Color32::TRANSPARENT };
    ui.painter().rect_filled(r, 7.0, fill);
    w::paint_icon(ui, icon, Rect::from_center_size(pos2(r.left() + 20.0, r.center().y), egui::Vec2::splat(16.0)), if on { t.accent_text } else { t.text_dim });
    ui.painter().text(pos2(r.left() + 40.0, r.center().y), Align2::LEFT_CENTER, label, if on { medium_font(13.0) } else { FontId::proportional(13.0) }, if on { t.text } else { t.text_dim });
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A start-page card (Tellus template card: picture on top, then the text).
fn card(ui: &mut egui::Ui, width: f32, add: impl FnOnce(&mut egui::Ui)) {
    let t = w::tokens(ui);
    egui::Frame::NONE.fill(t.card).stroke(Stroke::new(1.0_f32, t.separator)).corner_radius(10).show(ui, |ui| {
        ui.set_width(width);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            add(ui);
        });
    });
}

fn thumb_bg(p: &egui::Painter, r: Rect, t: &Tokens) {
    p.rect_filled(r, egui::CornerRadius { nw: 10, ne: 10, sw: 0, se: 0 }, if t.dark { Color32::from_rgb(27, 28, 31) } else { Color32::from_rgb(241, 242, 244) });
    // the dot grid of the Tellus canvas
    let step = 16.0;
    let mut y = r.top() + step / 2.0;
    while y < r.bottom() {
        let mut x = r.left() + step / 2.0;
        while x < r.right() {
            p.circle_filled(pos2(x, y), 0.9, t.canvas_dot);
            x += step;
        }
        y += step;
    }
}

/// A star: the host in the middle, guests around it, media flowing along the spokes.
fn thumb_host(p: &egui::Painter, r: Rect, t: &Tokens) {
    thumb_bg(p, r, t);
    let c = r.center();
    let s = r.height();
    let n = 5;
    for i in 0..n {
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::TAU / n as f32;
        let q = c + vec2(a.cos() * s * 0.62, a.sin() * s * 0.34);
        p.line_segment([c, q], Stroke::new(2.0_f32, t.accent.gamma_multiply(0.6)));
        w::avatar(p, q, s * 0.075, i as u32 + 1, ["A", "B", "C", "D", "E"][i]);
    }
    p.circle_filled(c, s * 0.16, t.accent);
    p.text(c, Align2::CENTER_CENTER, "Host", medium_font(s * 0.085), Color32::WHITE);
}

/// A guest's line to the host's meeting.
fn thumb_join(p: &egui::Painter, r: Rect, t: &Tokens) {
    thumb_bg(p, r, t);
    let s = r.height();
    let a = r.center() - vec2(s * 0.7, 0.0);
    let b = r.center() + vec2(s * 0.7, 0.0);
    let n = 9;
    for i in 0..n {
        let x0 = a.x + s * 0.14 + i as f32 * (b.x - a.x - s * 0.36) / n as f32;
        p.line_segment([pos2(x0, a.y), pos2(x0 + s * 0.05, a.y)], Stroke::new(2.5_f32, t.tools.water));
    }
    let tip = pos2(b.x - s * 0.18, a.y);
    p.add(egui::Shape::convex_polygon(vec![tip, tip + vec2(-s * 0.06, -s * 0.045), tip + vec2(-s * 0.06, s * 0.045)], t.tools.water, Stroke::NONE));
    w::avatar(p, a, s * 0.11, 2, "You");
    p.circle_filled(b, s * 0.16, t.accent);
    p.text(b, Align2::CENTER_CENTER, "Host", medium_font(s * 0.085), Color32::WHITE);
    p.text(pos2(r.center().x, a.y - s * 0.16), Align2::CENTER_CENTER, "meeting code = host's key", FontId::monospace(s * 0.065), t.text_dim);
}

// ---------------------------------------------------------------------------------------
// screenshots of the app's own frames (CORAMMEET_SHOT=out.png [CORAMMEET_SCENE=home|call|share]
// [CORAMMEET_LIGHT=1]); the call scenes add made-up participants to a real hosted meeting.

struct Shot {
    path: String,
    scene: String,
    frame: u32,
    asked: bool,
}

impl Shot {
    fn from_env() -> Option<Shot> {
        let path = std::env::var("CORAMMEET_SHOT").ok()?;
        Some(Shot { path, scene: std::env::var("CORAMMEET_SCENE").unwrap_or_else(|_| "home".into()), frame: 0, asked: false })
    }
}

fn demo_picture(w: usize, h: usize, seed: u32, screen: bool) -> egui::ColorImage {
    let mut img = egui::ColorImage::new([w, h], Color32::BLACK);
    let base = w::person_colour(seed);
    for y in 0..h {
        for x in 0..w {
            let fx = x as f32 / w as f32;
            let fy = y as f32 / h as f32;
            img.pixels[y * w + x] = if screen {
                // a slide: title bar, text lines and a bar chart
                if fy < 0.12 {
                    Color32::from_rgb(47, 116, 208)
                } else if (0.2..0.24).contains(&fy) && fx > 0.06 && fx < 0.55 || (0.3..0.33).contains(&fy) && fx > 0.06 && fx < 0.45 || (0.38..0.41).contains(&fy) && fx > 0.06 && fx < 0.5 {
                    Color32::from_gray(70)
                } else if fx > 0.6 && fx < 0.94 && fy > 0.25 && fy < 0.85 && {
                    let bar = ((fx - 0.6) / 0.068) as usize;
                    let top = 0.85 - [0.25, 0.4, 0.33, 0.52, 0.45][bar.min(4)];
                    fy > top && ((fx - 0.6) / 0.068).fract() < 0.7
                } {
                    Color32::from_rgb(46, 158, 75)
                } else {
                    Color32::from_gray(246)
                }
            } else {
                // a soft "person" silhouette on a coloured backdrop
                let dx = fx - 0.5;
                let head = (dx * dx * 3.2 + (fy - 0.42) * (fy - 0.42)).sqrt() < 0.17;
                let body = fy > 0.66 && (dx * dx * 1.2 + (fy - 1.0) * (fy - 1.0)).sqrt() < 0.36;
                if head || body {
                    Color32::from_rgb(222, 196, 170)
                } else {
                    let k = 0.55 + 0.35 * fy;
                    Color32::from_rgb((base.r() as f32 * k) as u8, (base.g() as f32 * k) as u8, (base.b() as f32 * k) as u8)
                }
            };
        }
    }
    img
}

impl App {
    fn shot_step(&mut self, ctx: &egui::Context) {
        let Some(mut shot) = self.shot.take() else { return };
        shot.frame += 1;
        if shot.frame == 1 {
            // pictures are dark unless CORAMMEET_LIGHT is set (the saved theme is not changed)
            let light = std::env::var_os("CORAMMEET_LIGHT").is_some();
            theme::apply(ctx, if light { Tokens::LIGHT } else { Tokens::DARK });
            // a neutral demo name (not the account's), never saved
            self.settings.name = std::env::var("CORAMMEET_NAME").unwrap_or_else(|_| "Alex Kim".into());
            if shot.scene != "home" {
                if let Ok(mut c) = Call::new(ctx, self.rt.handle(), self.settings.name.clone(), None) {
                    c.cam_stop.store(true, Ordering::Relaxed);
                    c.my_cam = Some((ctx.load_texture("my-cam", demo_picture(384, 216, 0, false), TextureOptions::LINEAR), [384, 216]));
                    for (id, name, mic) in [(1, "Alice Chen", true), (2, "Bram de Vries", false), (3, "Kanya S.", true)] {
                        let info = PeerInfo { id, name: name.into(), mic, cam: id != 3, sharing: false };
                        let cam = (id != 3).then(|| (ctx.load_texture(format!("c{id}"), demo_picture(384, 216, id, false), TextureOptions::LINEAR), [384, 216], Instant::now() + Duration::from_secs(3600)));
                        c.members.insert(id, Member { info, cam, screen: None });
                    }
                    c.chat.push(ChatLine { from: None, name: String::new(), text: "Alice Chen joined".into(), at: "10:02".into() });
                    c.chat.push(ChatLine { from: Some(1), name: "Alice Chen".into(), text: "Hi all, I'll share the site plan.".into(), at: "10:03".into() });
                    c.chat.push(ChatLine { from: Some(2), name: "Bram de Vries".into(), text: "Sounds good. Can you zoom into section B?".into(), at: "10:04".into() });
                    c.invite = Some(("ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6".into(), true));
                    c.routes.insert(1, net::Route::Direct { rtt_ms: 14 });
                    c.routes.insert(2, net::Route::Relayed { rtt_ms: 86 });
                    c.routes.insert(3, net::Route::Direct { rtt_ms: 3 });
                    if shot.scene == "firewall" {
                        c.invite = Some(("ae58ff8833241ac82d6ff7611046ed67b5072d142c588d0063e942d9a75502b6@192.168.1.20:50001".into(), false));
                    }
                    if shot.scene == "funnel" {
                        c.funnel = Some(net::FunnelState::Active);
                    }
                    if shot.scene == "people" {
                        c.side_open = true;
                        c.side_tab = 0;
                    }
                    if shot.scene == "share" {
                        let m = c.members.get_mut(&1).unwrap();
                        m.info.sharing = true;
                        m.screen = Some((ctx.load_texture("s1", demo_picture(1600, 1000, 9, true), TextureOptions::LINEAR), [1600, 1000], Instant::now()));
                        c.stage = Some(1);
                        c.side_open = true;
                        c.side_tab = 1;
                    }
                    self.call = Some(c);
                }
            }
        }
        // the demo's cameras stay "fresh"; no device warnings in the pictures
        if let Some(c) = &mut self.call {
            c.cam_preview.lock().unwrap().note.clear();
            if let Some(a) = &mut c.audio {
                a.problems.clear();
            }
            for m in c.members.values_mut() {
                if let Some((_, _, at)) = &mut m.cam {
                    *at = Instant::now();
                }
            }
        }
        if shot.frame == 20 && !shot.asked {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
            shot.asked = true;
        }
        let img = ctx.input(|i| i.raw.events.iter().find_map(|e| if let egui::Event::Screenshot { image, .. } = e { Some(image.clone()) } else { None }));
        if let Some(img) = img {
            let [w, h] = img.size;
            let raw: Vec<u8> = img.pixels.iter().flat_map(|p| p.to_array()).collect();
            if let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, raw) {
                let _ = buf.save(&shot.path);
            }
            self.call = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        ctx.request_repaint();
        self.shot = Some(shot);
    }
}

/// Opens a web page in the default browser.
fn open_url(url: &str) {
    let program = if cfg!(windows) { "explorer" } else if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let _ = std::process::Command::new(program).arg(url).spawn();
}
