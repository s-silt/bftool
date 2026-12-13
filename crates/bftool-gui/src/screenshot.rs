//! 纯演示合成模式四视图截图驱动（供 UI 自动化视觉巡检，绝不触碰真实卷）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;

use crate::app::{App, View};

pub type CaptureCompletion = Arc<Mutex<Option<Result<usize, String>>>>;

pub struct ScreenshotRunner {
    pub output_dir: PathBuf,
    pub requested_screenshot: bool,
    pub settle_frames: usize,
    pub saved_count: usize,
    pub completion: CaptureCompletion,
    waiting_since: Option<Instant>,
}

impl ScreenshotRunner {
    pub fn new(output_dir: PathBuf) -> std::io::Result<Self> {
        std::fs::create_dir_all(&output_dir)?;
        Ok(Self {
            output_dir,
            requested_screenshot: false,
            settle_frames: 4,
            saved_count: 0,
            completion: Arc::new(Mutex::new(None)),
            waiting_since: None,
        })
    }

    fn finish(&mut self, result: Result<usize, String>, ctx: &egui::Context) {
        if let Ok(mut slot) = self.completion.lock() {
            *slot = Some(result);
        }
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    pub fn step(&mut self, app: &mut App, ctx: &egui::Context) {
        const PAGES: [(View, &str); 4] = [
            (View::Backup, "01_backup"),
            (View::History, "02_history"),
            (View::Verify, "03_verify"),
            (View::Settings, "04_settings"),
        ];

        if self.completion.lock().map(|c| c.is_some()).unwrap_or(true) {
            return;
        }
        if !app.backend.is_demo() {
            self.finish(Err("screenshot runner requires demo backend".into()), ctx);
            return;
        }

        let events = ctx.input(|i| i.raw.events.clone());
        for ev in events {
            if let egui::Event::Screenshot {
                image, user_data, ..
            } = ev
            {
                let idx = user_data
                    .data
                    .as_ref()
                    .and_then(|d| d.downcast_ref::<usize>())
                    .copied()
                    .unwrap_or(self.saved_count);
                if let Some((_, name)) = PAGES.get(idx) {
                    let path = self.output_dir.join(format!("{name}.ppm"));
                    let mut buf =
                        format!("P6\n{} {}\n255\n", image.size[0], image.size[1]).into_bytes();
                    for px in &image.pixels {
                        buf.extend_from_slice(&[px.r(), px.g(), px.b()]);
                    }
                    if let Err(err) = std::fs::write(&path, buf) {
                        self.finish(Err(format!("write screenshot failed: {err}")), ctx);
                        return;
                    }
                    self.saved_count += 1;
                    self.requested_screenshot = false;
                    self.settle_frames = 4;
                    self.waiting_since = None;
                }
            }
        }

        if self.saved_count >= PAGES.len() {
            self.finish(Ok(self.saved_count), ctx);
            return;
        }

        let (view, _) = PAGES[self.saved_count];
        app.view = view;
        if self.settle_frames > 0 {
            self.settle_frames -= 1;
            ctx.request_repaint();
            return;
        }
        if !self.requested_screenshot {
            self.requested_screenshot = true;
            self.waiting_since = Some(Instant::now());
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::new(
                self.saved_count,
            )));
            ctx.request_repaint();
        } else if self
            .waiting_since
            .is_some_and(|t| t.elapsed() > Duration::from_secs(10))
        {
            self.finish(Err("screenshot timeout".into()), ctx);
        }
    }
}
