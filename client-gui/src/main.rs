#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod platform;
mod tray;

use base64::Engine;
use core::{ping_server, start_client, ClientConfig, ClientHandle};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tray::{TrayAction, TrayController};

#[derive(Serialize, Deserialize, Clone)]
struct Profile {
    name: String,
    host: String,
    port: u16,
    token: String,
    #[serde(default = "default_socks")]
    socks_bind: String,
    #[serde(default = "default_http")]
    http_bind: String,
    #[serde(default = "default_true")]
    use_yamux: bool,
}

fn default_socks() -> String {
    "127.0.0.1:1080".into()
}
fn default_http() -> String {
    "127.0.0.1:8080".into()
}
fn default_true() -> bool {
    true
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            name: "Основной".into(),
            host: "example.com".into(),
            port: 4000,
            token: String::new(),
            socks_bind: default_socks(),
            http_bind: default_http(),
            use_yamux: true,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct AppConfig {
    profiles: Vec<Profile>,
    active_profile: usize,
    dark_mode: bool,
    auto_connect: bool,
    start_minimized: bool,
    minimize_to_tray: bool,
    autostart_windows: bool,
    auto_system_proxy: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            profiles: vec![Profile::default()],
            active_profile: 0,
            dark_mode: true,
            auto_connect: false,
            start_minimized: false,
            minimize_to_tray: true,
            autostart_windows: false,
            auto_system_proxy: false,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct SharePayload {
    name: String,
    host: String,
    port: u16,
    token: String,
    #[serde(default = "default_true")]
    use_yamux: bool,
}

fn config_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.join("client.toml");
        }
    }
    PathBuf::from("client.toml")
}

fn load_config() -> AppConfig {
    let path = config_path();
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(mut cfg) = toml::from_str::<AppConfig>(&raw) {
            if cfg.profiles.is_empty() {
                cfg.profiles.push(Profile::default());
            }
            if cfg.active_profile >= cfg.profiles.len() {
                cfg.active_profile = 0;
            }
            return cfg;
        }
    }
    AppConfig::default()
}

fn save_config(cfg: &AppConfig) {
    let path = config_path();
    if let Ok(raw) = toml::to_string_pretty(cfg) {
        let _ = std::fs::write(path, raw);
    }
}

fn main() -> eframe::Result<()> {
    let cfg = load_config();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([440.0, 480.0])
            .with_min_inner_size([420.0, 440.0])
            .with_visible(!cfg.start_minimized),
        ..Default::default()
    };

    eframe::run_native(
        "RusTunnel",
        options,
        Box::new(move |cc| Ok(Box::new(TunnelApp::new(cc, cfg)))),
    )
}

struct TunnelApp {
    rt: tokio::runtime::Runtime,
    cfg: AppConfig,
    port_text: String,
    handle: Option<ClientHandle>,
    status: String,
    tray: Option<TrayController>,
    window_visible: bool,
    allow_close: bool,
    show_help: bool,
    show_import: bool,
    import_text: String,
    notice: Option<(String, Instant)>,
    system_proxy_on: bool,

    // Скорость и пинг
    last_sample: Instant,
    last_tx: u64,
    last_rx: u64,
    tx_speed: f64,
    rx_speed: f64,
    ping_result: Arc<Mutex<Option<String>>>,
}

impl TunnelApp {
    fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig) -> Self {
        let port_text = cfg.profiles[cfg.active_profile].port.to_string();
        let tray = TrayController::new(cc.egui_ctx.clone());
        let window_visible = !cfg.start_minimized;

        cc.egui_ctx.set_visuals(if cfg.dark_mode {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        });

        let mut app = Self {
            rt: tokio::runtime::Runtime::new().expect("tokio runtime"),
            cfg,
            port_text,
            handle: None,
            status: "Отключено".into(),
            tray,
            window_visible,
            allow_close: false,
            show_help: false,
            show_import: false,
            import_text: String::new(),
            notice: None,
            system_proxy_on: false,
            last_sample: Instant::now(),
            last_tx: 0,
            last_rx: 0,
            tx_speed: 0.0,
            rx_speed: 0.0,
            ping_result: Arc::new(Mutex::new(None)),
        };

        if app.cfg.auto_connect {
            app.connect();
        }
        app
    }

    fn set_notice(&mut self, msg: impl Into<String>) {
        self.notice = Some((msg.into(), Instant::now()));
    }

    fn current_profile(&self) -> &Profile {
        &self.cfg.profiles[self.cfg.active_profile]
    }

    fn current_profile_mut(&mut self) -> &mut Profile {
        &mut self.cfg.profiles[self.cfg.active_profile]
    }

    fn connect(&mut self) {
        if self.handle.is_some() {
            return;
        }
        let port = match self.port_text.trim().parse::<u16>() {
            Ok(p) => {
                self.current_profile_mut().port = p;
                p
            }
            Err(_) => {
                self.status = "Ошибка: некорректный порт".into();
                return;
            }
        };

        save_config(&self.cfg);
        let p = self.current_profile().clone();
        let client_cfg = ClientConfig {
            server_host: p.host.trim().to_string(),
            server_port: port,
            token: p.token.clone(),
            socks_bind: p.socks_bind.trim().to_string(),
            http_bind: p.http_bind.trim().to_string(),
            use_yamux: p.use_yamux,
        };

        match self.rt.block_on(start_client(client_cfg)) {
            Ok(h) => {
                self.handle = Some(h);
                self.last_tx = 0;
                self.last_rx = 0;
                self.tx_speed = 0.0;
                self.rx_speed = 0.0;
                self.last_sample = Instant::now();
                let mode = if p.use_yamux { "Yamux" } else { "Direct" };
                self.status = format!("Подключено ({})", mode);
                if let Some(t) = &self.tray {
                    t.set_connected(true);
                }
                if self.cfg.auto_system_proxy {
                    if let Err(e) = platform::set_system_proxy(true, &p.http_bind) {
                        self.set_notice(format!("Системный прокси: {}", e));
                    } else {
                        self.system_proxy_on = true;
                    }
                }
            }
            Err(e) => {
                self.status = format!("Ошибка: {}", e);
            }
        }
    }

    fn disconnect(&mut self) {
        if let Some(mut h) = self.handle.take() {
            h.stop();
        }
        if self.system_proxy_on {
            let _ = platform::set_system_proxy(false, "");
            self.system_proxy_on = false;
        }
        self.tx_speed = 0.0;
        self.rx_speed = 0.0;
        self.status = "Отключено".into();
        if let Some(t) = &self.tray {
            t.set_connected(false);
        }
    }

    fn trigger_ping(&mut self) {
        let host = self.current_profile().host.trim().to_string();
        let port = self.port_text.trim().parse::<u16>().unwrap_or(4000);
        let slot = self.ping_result.clone();
        *slot.lock().unwrap() = Some("Проверка...".into());
        self.rt.spawn(async move {
            let text = match ping_server(host, port).await {
                Ok(ms) => format!("Пинг (TLS 1.3): {} мс", ms),
                Err(e) => format!("Ошибка пинга: {}", e),
            };
            *slot.lock().unwrap() = Some(text);
        });
    }

    fn export_profile_link(&self) -> String {
        let p = self.current_profile();
        let payload = SharePayload {
            name: p.name.clone(),
            host: p.host.clone(),
            port: p.port,
            token: p.token.clone(),
            use_yamux: p.use_yamux,
        };
        let json = serde_json::to_vec(&payload).unwrap_or_default();
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json);
        format!("rustunnel://{}", b64)
    }

    fn import_profile_link(&mut self, link: &str) -> Result<(), String> {
        let raw = link
            .trim()
            .strip_prefix("rustunnel://")
            .ok_or_else(|| "Ссылка должна начинаться с rustunnel://".to_string())?;
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|e| format!("Ошибка base64: {}", e))?;
        let payload: SharePayload =
            serde_json::from_slice(&bytes).map_err(|e| format!("Ошибка JSON: {}", e))?;

        self.cfg.profiles.push(Profile {
            name: payload.name,
            host: payload.host,
            port: payload.port,
            token: payload.token,
            socks_bind: default_socks(),
            http_bind: default_http(),
            use_yamux: payload.use_yamux,
        });
        self.cfg.active_profile = self.cfg.profiles.len() - 1;
        self.port_text = self.current_profile().port.to_string();
        save_config(&self.cfg);
        Ok(())
    }
}

fn format_bytes(b: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let bf = b as f64;
    if bf >= GB {
        format!("{:.2} GB", bf / GB)
    } else if bf >= MB {
        format!("{:.2} MB", bf / MB)
    } else if bf >= KB {
        format!("{:.1} KB", bf / KB)
    } else {
        format!("{} B", b)
    }
}

fn format_speed(bps: f64) -> String {
    if bps >= 1024.0 * 1024.0 {
        format!("{:.2} MB/s", bps / (1024.0 * 1024.0))
    } else if bps >= 1024.0 {
        format!("{:.1} KB/s", bps / 1024.0)
    } else {
        format!("{:.0} B/s", bps)
    }
}

impl eframe::App for TunnelApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.disconnect();
        save_config(&self.cfg);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Обработка F1 (справка)
        if ctx.input(|i| i.key_pressed(egui::Key::F1)) {
            self.show_help = !self.show_help;
        }

        // Обработка событий системного трея
        let mut tray_actions = Vec::new();
        if let Some(t) = &self.tray {
            while let Some(a) = t.try_recv() {
                tray_actions.push(a);
            }
        }
        for action in tray_actions {
            match action {
                TrayAction::ToggleVisible => {
                    self.window_visible = !self.window_visible;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(self.window_visible));
                    if self.window_visible {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                    }
                }
                TrayAction::ToggleConnect => {
                    if self.handle.is_some() {
                        self.disconnect();
                    } else {
                        self.connect();
                    }
                }
                TrayAction::Quit => {
                    self.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        // Перехват закрытия окна -> свернуть в трей
        if ctx.input(|i| i.viewport().close_requested()) && !self.allow_close {
            if self.cfg.minimize_to_tray && self.tray.is_some() {
                ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                self.window_visible = false;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }

        // Обновление скорости раз в 500 мс
        let connected = self.handle.is_some();
        if connected {
            ctx.request_repaint_after(Duration::from_millis(500));
            let dt = self.last_sample.elapsed().as_secs_f64();
            if dt >= 0.5 {
                if let Some(h) = &self.handle {
                    let tx = h.stats.tx_bytes.load(Ordering::Relaxed);
                    let rx = h.stats.rx_bytes.load(Ordering::Relaxed);
                    self.tx_speed = tx.saturating_sub(self.last_tx) as f64 / dt;
                    self.rx_speed = rx.saturating_sub(self.last_rx) as f64 / dt;
                    self.last_tx = tx;
                    self.last_rx = rx;
                    self.last_sample = Instant::now();
                }
            }
        }

        // Автоскрытие уведомлений через 3 секунды
        if let Some((_, ts)) = &self.notice {
            if ts.elapsed() > Duration::from_secs(3) {
                self.notice = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(300));
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            // Верхняя панель: заголовок, тема, справка
            ui.horizontal(|ui| {
                ui.heading("RusTunnel");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("? (F1)").clicked() {
                        self.show_help = !self.show_help;
                    }
                    let theme_label = if self.cfg.dark_mode { "☀ День" } else { "🌙 Ночь" };
                    if ui.button(theme_label).clicked() {
                        self.cfg.dark_mode = !self.cfg.dark_mode;
                        ctx.set_visuals(if self.cfg.dark_mode {
                            egui::Visuals::dark()
                        } else {
                            egui::Visuals::light()
                        });
                        save_config(&self.cfg);
                    }
                });
            });
            ui.separator();

            // Профили
            ui.horizontal(|ui| {
                ui.label("Профиль:");
                let current_name = self.current_profile().name.clone();
                let mut selected = self.cfg.active_profile;
                egui::ComboBox::from_id_salt("profile_select")
                    .selected_text(current_name)
                    .show_ui(ui, |ui| {
                        for (i, p) in self.cfg.profiles.iter().enumerate() {
                            ui.add_enabled_ui(!connected, |ui| {
                                ui.selectable_value(&mut selected, i, &p.name);
                            });
                        }
                    });
                if selected != self.cfg.active_profile && !connected {
                    self.cfg.active_profile = selected;
                    self.port_text = self.current_profile().port.to_string();
                    save_config(&self.cfg);
                }

                if ui.add_enabled(!connected, egui::Button::new("+")).on_hover_text("Новый профиль").clicked() {
                    let n = self.cfg.profiles.len() + 1;
                    self.cfg.profiles.push(Profile {
                        name: format!("Профиль {}", n),
                        ..Profile::default()
                    });
                    self.cfg.active_profile = self.cfg.profiles.len() - 1;
                    self.port_text = self.current_profile().port.to_string();
                    save_config(&self.cfg);
                }

                let can_del = !connected && self.cfg.profiles.len() > 1;
                if ui.add_enabled(can_del, egui::Button::new("Удалить")).clicked() {
                    self.cfg.profiles.remove(self.cfg.active_profile);
                    if self.cfg.active_profile >= self.cfg.profiles.len() {
                        self.cfg.active_profile = self.cfg.profiles.len() - 1;
                    }
                    self.port_text = self.current_profile().port.to_string();
                    save_config(&self.cfg);
                }
            });

            ui.add_space(6.0);

            // Поля профиля
            let mut changed = false;
            egui::Grid::new("cfg_grid")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Имя:");
                    changed |= ui
                        .add_enabled(!connected, egui::TextEdit::singleline(&mut self.cfg.profiles[self.cfg.active_profile].name).desired_width(290.0))
                        .changed();
                    ui.end_row();

                    ui.label("Домен:");
                    changed |= ui
                        .add_enabled(!connected, egui::TextEdit::singleline(&mut self.cfg.profiles[self.cfg.active_profile].host).desired_width(290.0))
                        .changed();
                    ui.end_row();

                    ui.label("Порт:");
                    if ui
                        .add_enabled(!connected, egui::TextEdit::singleline(&mut self.port_text).desired_width(290.0))
                        .changed()
                    {
                        if let Ok(p) = self.port_text.trim().parse::<u16>() {
                            self.cfg.profiles[self.cfg.active_profile].port = p;
                            changed = true;
                        }
                    }
                    ui.end_row();

                    ui.label("Токен:");
                    changed |= ui
                        .add_enabled(
                            !connected,
                            egui::TextEdit::singleline(&mut self.cfg.profiles[self.cfg.active_profile].token)
                                .password(true)
                                .desired_width(290.0),
                        )
                        .changed();
                    ui.end_row();

                    ui.label("SOCKS5:");
                    changed |= ui
                        .add_enabled(!connected, egui::TextEdit::singleline(&mut self.cfg.profiles[self.cfg.active_profile].socks_bind).desired_width(290.0))
                        .changed();
                    ui.end_row();

                    ui.label("HTTP-прокси:");
                    changed |= ui
                        .add_enabled(!connected, egui::TextEdit::singleline(&mut self.cfg.profiles[self.cfg.active_profile].http_bind).desired_width(290.0))
                        .changed();
                    ui.end_row();
                });

            ui.add_space(4.0);
            ui.horizontal(|ui| {
                changed |= ui
                    .add_enabled(!connected, egui::Checkbox::new(&mut self.cfg.profiles[self.cfg.active_profile].use_yamux, "Мультиплексирование (Yamux)"))
                    .changed();
            });
            if changed {
                save_config(&self.cfg);
            }

            ui.add_space(6.0);

            // Кнопки управления
            ui.horizontal(|ui| {
                if !connected {
                    if ui.button("▶ Подключиться").clicked() {
                        self.connect();
                    }
                } else if ui.button("⏹ Отключиться").clicked() {
                    self.disconnect();
                }

                if ui.button("Пинг / Тест").clicked() {
                    self.trigger_ping();
                }

                if ui.button("Экспорт").on_hover_text("Скопировать rustunnel:// ссылку").clicked() {
                    let link = self.export_profile_link();
                    ctx.copy_text(link);
                    self.set_notice("Ссылка rustunnel:// скопирована в буфер");
                }

                if ui.add_enabled(!connected, egui::Button::new("Импорт")).clicked() {
                    self.show_import = true;
                }
            });

            if let Some(ping_txt) = self.ping_result.lock().unwrap().clone() {
                ui.small(ping_txt);
            }

            ui.add_space(6.0);
            ui.separator();

            // Настройки поведения и системный прокси
            let mut opt_changed = false;
            ui.horizontal(|ui| {
                let mut sys_proxy = self.system_proxy_on;
                if ui
                    .add_enabled(connected, egui::Checkbox::new(&mut sys_proxy, "Системный прокси (Windows)"))
                    .changed()
                {
                    let http = self.current_profile().http_bind.clone();
                    match platform::set_system_proxy(sys_proxy, &http) {
                        Ok(()) => {
                            self.system_proxy_on = sys_proxy;
                            self.set_notice(if sys_proxy {
                                "Системный прокси включён"
                            } else {
                                "Системный прокси отключён"
                            });
                        }
                        Err(e) => self.set_notice(e),
                    }
                }
                opt_changed |= ui
                    .checkbox(&mut self.cfg.auto_system_proxy, "Включать автоматически")
                    .changed();
            });

            ui.horizontal(|ui| {
                opt_changed |= ui.checkbox(&mut self.cfg.auto_connect, "Автоподключение").changed();
                opt_changed |= ui.checkbox(&mut self.cfg.minimize_to_tray, "Сворачивать в трей").changed();
            });

            ui.horizontal(|ui| {
                opt_changed |= ui.checkbox(&mut self.cfg.start_minimized, "Запуск свёрнутым").changed();
                if ui.checkbox(&mut self.cfg.autostart_windows, "Автозапуск Windows").changed() {
                    if let Err(e) = platform::set_autostart(self.cfg.autostart_windows) {
                        self.cfg.autostart_windows = !self.cfg.autostart_windows;
                        self.set_notice(e);
                    } else {
                        opt_changed = true;
                    }
                }
            });
            if opt_changed {
                save_config(&self.cfg);
            }

            ui.add_space(6.0);
            ui.separator();

            // Статус и статистика
            ui.horizontal(|ui| {
                ui.strong(format!("Статус: {}", self.status));
                if let Some(h) = &self.handle {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.small_button("Сброс").clicked() {
                            h.stats.reset_counters();
                            self.last_tx = 0;
                            self.last_rx = 0;
                        }
                    });
                }
            });

            if let Some(h) = &self.handle {
                let tx = h.stats.tx_bytes.load(Ordering::Relaxed);
                let rx = h.stats.rx_bytes.load(Ordering::Relaxed);
                let conns = h.stats.active_conns.load(Ordering::Relaxed);
                ui.label(format!(
                    "Всего: ↑ {}  |  ↓ {}  |  Сессий: {}",
                    format_bytes(tx),
                    format_bytes(rx),
                    conns
                ));
                ui.label(format!(
                    "Скорость: ↑ {}  |  ↓ {}",
                    format_speed(self.tx_speed),
                    format_speed(self.rx_speed)
                ));
            }

            if let Some((msg, _)) = &self.notice {
                ui.add_space(4.0);
                ui.colored_label(egui::Color32::from_rgb(46, 204, 113), msg);
            }
        });

        // Окно импорта rustunnel://
        if self.show_import {
            let mut open = true;
            egui::Window::new("Импорт профиля")
                .open(&mut open)
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("Вставьте ссылку rustunnel://...");
                    ui.text_edit_singleline(&mut self.import_text);
                    ui.horizontal(|ui| {
                        if ui.button("Добавить").clicked() {
                            let link = self.import_text.clone();
                            match self.import_profile_link(&link) {
                                Ok(()) => {
                                    self.import_text.clear();
                                    self.show_import = false;
                                    self.set_notice("Профиль импортирован");
                                }
                                Err(e) => self.set_notice(e),
                            }
                        }
                        if ui.button("Отмена").clicked() {
                            self.show_import = false;
                        }
                    });
                });
            if !open {
                self.show_import = false;
            }
        }

        // Окно справки (F1)
        if self.show_help {
            let mut open = true;
            egui::Window::new("Справка — RusTunnel (F1)")
                .open(&mut open)
                .resizable(true)
                .default_width(390.0)
                .show(ctx, |ui| {
                    egui::ScrollArea::vertical().show(ui, |ui| {
                        ui.strong("Подключение браузера");
                        ui.label("• SOCKS5: 127.0.0.1:1080 (без логина и пароля, включите проксирование DNS).");
                        ui.label("• HTTP-прокси: 127.0.0.1:8080 (используется системным прокси Windows).");
                        ui.add_space(6.0);

                        ui.strong("Системный прокси (Windows)");
                        ui.label("Галочка «Системный прокси» автоматически прописывает 127.0.0.1:8080 в настройках Windows и снимает его при отключении или выходе.");
                        ui.add_space(6.0);

                        ui.strong("Мультиплексирование (Yamux)");
                        ui.label("Пропускает все соединения через один постоянный TLS 1.3 канал без повторных рукопожатий. Ускоряет открытие страниц на стабильном канале; на плохом мобильном интернете можно отключить.");
                        ui.add_space(6.0);

                        ui.strong("Профили и ссылки");
                        ui.label("Настройки автоматически сохраняются в client.toml рядом с программой. Кнопка «Экспорт» копирует ссылку rustunnel:// для быстрого переноса.");
                        ui.add_space(6.0);

                        ui.strong("Трей и горячие клавиши");
                        ui.label("• F1 — открыть/закрыть справку.");
                        ui.label("• Закрытие окна (X) сворачивает клиент в трей; полный выход — через меню иконки в трее.");
                    });
                });
            if !open {
                self.show_help = false;
            }
        }
    }
}
