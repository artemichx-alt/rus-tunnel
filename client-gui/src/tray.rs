#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    ToggleVisible,
    ToggleConnect,
    Quit,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
pub struct TrayController {
    _tray: tray_icon::TrayIcon,
    rx: std::sync::mpsc::Receiver<TrayAction>,
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub struct TrayController;

impl TrayController {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub fn new(ctx: eframe::egui::Context) -> Option<Self> {
        use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
        use tray_icon::{Icon, TrayIconBuilder, TrayIconEvent};

        let menu = Menu::new();
        let item_show = MenuItem::new("Показать / Скрыть", true, None);
        let item_toggle = MenuItem::new("Подключиться / Отключиться", true, None);
        let item_quit = MenuItem::new("Выход", true, None);

        let id_show = item_show.id().clone();
        let id_toggle = item_toggle.id().clone();
        let id_quit = item_quit.id().clone();

        let _ = menu.append_items(&[
            &item_show,
            &item_toggle,
            &PredefinedMenuItem::separator(),
            &item_quit,
        ]);

        let icon = make_icon(52, 152, 219)?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("RusTunnel (TLS 1.3)")
            .with_icon(icon)
            .build()
            .ok()?;

        let (tx, rx) = std::sync::mpsc::channel();

        // Фоновый поток слушает события трея даже когда окно скрыто
        std::thread::spawn(move || {
            let menu_rx = MenuEvent::receiver();
            let tray_rx = TrayIconEvent::receiver();
            loop {
                let mut woke = false;
                while let Ok(ev) = menu_rx.try_recv() {
                    if ev.id == id_show {
                        let _ = tx.send(TrayAction::ToggleVisible);
                        woke = true;
                    } else if ev.id == id_toggle {
                        let _ = tx.send(TrayAction::ToggleConnect);
                        woke = true;
                    } else if ev.id == id_quit {
                        let _ = tx.send(TrayAction::Quit);
                        woke = true;
                    }
                }
                while let Ok(ev) = tray_rx.try_recv() {
                    if matches!(ev, TrayIconEvent::DoubleClick { .. }) {
                        let _ = tx.send(TrayAction::ToggleVisible);
                        woke = true;
                    }
                }
                if woke {
                    ctx.send_viewport_cmd(eframe::egui::ViewportCommand::Visible(true));
                    ctx.request_repaint();
                }
                std::thread::sleep(std::time::Duration::from_millis(80));
            }
        });

        Some(Self { _tray: tray, rx })
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn new(_ctx: eframe::egui::Context) -> Option<Self> {
        None
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub fn set_connected(&self, connected: bool) {
        let icon = if connected {
            make_icon(46, 204, 113) // зелёный
        } else {
            make_icon(149, 165, 166) // серый
        };
        if let Some(icon) = icon {
            let _ = self._tray.set_icon(Some(icon));
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn set_connected(&self, _connected: bool) {}

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    pub fn try_recv(&self) -> Option<TrayAction> {
        self.rx.try_recv().ok()
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    pub fn try_recv(&self) -> Option<TrayAction> {
        None
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn make_icon(r: u8, g: u8, b: u8) -> Option<tray_icon::Icon> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    let c = (size as f32) / 2.0 - 0.5;
    let rad = 13.0f32;
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 - c;
            let dy = y as f32 - c;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = (y * size + x) * 4;
            if dist <= rad {
                rgba[idx] = r;
                rgba[idx + 1] = g;
                rgba[idx + 2] = b;
                rgba[idx + 3] = 255;
            } else if dist <= rad + 1.5 {
                rgba[idx] = 255;
                rgba[idx + 1] = 255;
                rgba[idx + 2] = 255;
                rgba[idx + 3] = 220;
            }
        }
    }
    tray_icon::Icon::from_rgba(rgba, size as u32, size as u32).ok()
}
