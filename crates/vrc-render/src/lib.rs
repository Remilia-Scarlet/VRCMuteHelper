//! Pure-CPU Slint offscreen rendering platform and strongly typed UI hosts.
//!
//! Compiles `ui/*.slint` via `slint-build` and hosts all HUDs and the Settings window inside
//! a single process-wide [`VrcSlintPlatform`] backed by Slint's `SoftwareRenderer`:
//! - [`platform`]: Global [`VrcSlintPlatform`] installation and Windows clipboard bridge.
//! - [`markdown`]: Adapter converting `vrc_core::markdown` ASTs into Slint `MarkdownBlockItem` models.
//! - [`OffscreenSurface`]: Dirty-region CPU rasterizer producing premultiplied `RGBA8` buffers.
//! - [`SpeakHudHost`], [`TranslateHudHost`], [`SettingsWindowHost`], [`ChatboxPreviewHost`]:
//!   Bundled Slint component + [`OffscreenSurface`] wrappers for each UI window.

pub mod markdown;
pub mod platform;

use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, PremultipliedRgbaColor};
use slint::platform::{PointerEventButton, WindowEvent};
use slint::{LogicalPosition, PhysicalSize};
use thiserror::Error;

pub use platform::VrcSlintPlatform;
pub use slint::platform::Key;
pub use slint::{Color, ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};

slint::include_modules!();

/// Errors returned while initializing Slint components or capturing their software window adapters.
#[derive(Debug, Error)]
pub enum RenderError {
    #[error("Slint platform error: {0}")]
    Platform(#[from] slint::PlatformError),
    #[error("failed to capture MinimalSoftwareWindow for created Slint component")]
    MissingWindowAdapter,
}

/// Offscreen pure-CPU RGBA8 render surface bound to a Slint `MinimalSoftwareWindow`.
pub struct OffscreenSurface {
    window: Rc<MinimalSoftwareWindow>,
    width: u32,
    height: u32,
    pixels: Vec<PremultipliedRgbaColor>,
    rgba_bytes: Vec<u8>,
    retry_upload: bool,
}

impl OffscreenSurface {
    /// Allocate an offscreen premultiplied RGBA8 surface bound to `window` at `width x height` pixels.
    pub fn new(window: Rc<MinimalSoftwareWindow>, width: u32, height: u32) -> Self {
        let width = width.max(1);
        let height = height.max(1);
        window.set_size(PhysicalSize::new(width, height));
        let pixel_count = (width as usize) * (height as usize);
        Self {
            window,
            width,
            height,
            pixels: vec![PremultipliedRgbaColor::default(); pixel_count],
            rgba_bytes: vec![0u8; pixel_count * 4],
            retry_upload: false,
        }
    }

    /// Current physical surface width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Current physical surface height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Access the most recently rendered premultiplied RGBA8 pixel buffer.
    pub fn rgba_bytes(&self) -> &[u8] {
        &self.rgba_bytes
    }

    /// Resize the backing pixel buffer (call debounced after drag-resize finishes).
    pub fn resize(&mut self, width: u32, height: u32) {
        let width = width.max(1);
        let height = height.max(1);
        if self.width == width && self.height == height {
            return;
        }
        self.width = width;
        self.height = height;
        self.window.set_size(PhysicalSize::new(width, height));
        let pixel_count = (width as usize) * (height as usize);
        self.pixels.clear();
        self.pixels
            .resize(pixel_count, PremultipliedRgbaColor::default());
        self.rgba_bytes.clear();
        self.rgba_bytes.resize(pixel_count * 4, 0);
        // Explicitly request redraw so Slint re-renders immediately on the next frame
        // (essential for live drag-resize preview when no UI properties changed).
        self.window.request_redraw();
        self.retry_upload = false;
    }

    /// Re-queue the last rendered RGBA buffer for upload after a transient backend failure.
    pub fn mark_upload_failed(&mut self) {
        self.retry_upload = true;
    }

    /// Advance Slint timers/animations and render only if the window has dirty regions
    /// (or a previous upload was marked failed and needs retry).
    ///
    /// Returns `Some(&[u8])` containing RGBA8 bytes when ready to upload, or `None` if nothing changed.
    pub fn render_if_needed(&mut self) -> Option<&[u8]> {
        slint::platform::update_timers_and_animations();

        let width = self.width as usize;
        let pixels = &mut self.pixels;
        let redrawn = self.window.draw_if_needed(|renderer| {
            renderer.render(pixels, width);
        });

        if redrawn {
            for (px, dst) in self.pixels.iter().zip(self.rgba_bytes.chunks_exact_mut(4)) {
                dst[0] = px.red;
                dst[1] = px.green;
                dst[2] = px.blue;
                dst[3] = px.alpha;
            }
            self.retry_upload = false;
            return Some(&self.rgba_bytes);
        }

        if self.retry_upload {
            self.retry_upload = false;
            return Some(&self.rgba_bytes);
        }

        None
    }

    /// Inject a pointer move event at logical pixel coordinates `(x, y)`.
    pub fn inject_pointer_moved(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
    }

    /// Inject a left-button press event at logical pixel coordinates `(x, y)`.
    pub fn inject_pointer_pressed(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerPressed {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
    }

    /// Inject a left-button release event at logical pixel coordinates `(x, y)`.
    pub fn inject_pointer_released(&self, x: f32, y: f32) {
        self.window.dispatch_event(WindowEvent::PointerReleased {
            position: LogicalPosition::new(x, y),
            button: PointerEventButton::Left,
        });
    }

    /// Notify Slint that the pointer left the surface, clearing hover states.
    pub fn inject_pointer_exited(&self) {
        self.window.dispatch_event(WindowEvent::PointerExited);
    }

    /// Inject a scroll wheel / VR thumbstick scroll delta at `(x, y)`.
    pub fn inject_pointer_scrolled(&self, x: f32, y: f32, delta_x: f32, delta_y: f32) {
        self.window.dispatch_event(WindowEvent::PointerScrolled {
            position: LogicalPosition::new(x, y),
            delta_x,
            delta_y,
        });
    }

    /// Inject a Slint key-pressed event carrying character or special [`Key`] text.
    pub fn inject_key_pressed(&self, text: SharedString) {
        self.window.dispatch_event(WindowEvent::KeyPressed { text });
    }

    /// Inject a Slint key-released event carrying character or special [`Key`] text.
    pub fn inject_key_released(&self, text: SharedString) {
        self.window
            .dispatch_event(WindowEvent::KeyReleased { text });
    }

    /// Update Slint's window-active focus state (`WindowEvent::WindowActiveChanged`).
    pub fn inject_window_active(&self, active: bool) {
        self.window
            .dispatch_event(WindowEvent::WindowActiveChanged(active));
    }
}

/// Offscreen renderer host for the Speak HUD.
pub struct SpeakHudHost {
    pub ui: SpeakHud,
    pub surface: OffscreenSurface,
}

impl SpeakHudHost {
    /// Instantiate `SpeakHud` and bind it to an offscreen `width x height` software surface.
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let ui = SpeakHud::new()?;
        let window = VrcSlintPlatform::take_last_window().ok_or(RenderError::MissingWindowAdapter)?;
        let surface = OffscreenSurface::new(window, width, height);
        ui.window().show()?;
        Ok(Self { ui, surface })
    }
}

/// Offscreen renderer host for the Translate HUD.
pub struct TranslateHudHost {
    pub ui: TranslateHud,
    pub surface: OffscreenSurface,
}

impl TranslateHudHost {
    /// Instantiate `TranslateHud` and bind it to an offscreen `width x height` software surface.
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let ui = TranslateHud::new()?;
        let window = VrcSlintPlatform::take_last_window().ok_or(RenderError::MissingWindowAdapter)?;
        let surface = OffscreenSurface::new(window, width, height);
        ui.window().show()?;
        Ok(Self { ui, surface })
    }
}

/// Offscreen renderer host for the desktop Settings window.
pub struct SettingsWindowHost {
    pub ui: SettingsWindow,
    pub surface: OffscreenSurface,
}

impl SettingsWindowHost {
    /// Instantiate `SettingsWindow` and bind it to an offscreen `width x height` software surface.
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let ui = SettingsWindow::new()?;
        let window = VrcSlintPlatform::take_last_window().ok_or(RenderError::MissingWindowAdapter)?;
        let surface = OffscreenSurface::new(window, width, height);
        ui.window().show()?;
        Ok(Self { ui, surface })
    }
}

/// Offscreen renderer host for the desktop `--preview` VRChat Chatbox simulator widget.
pub struct ChatboxPreviewHost {
    pub ui: ChatboxPreview,
    pub surface: OffscreenSurface,
}

impl ChatboxPreviewHost {
    /// Instantiate `ChatboxPreview` and bind it to an offscreen `width x height` software surface.
    pub fn new(width: u32, height: u32) -> Result<Self, RenderError> {
        let ui = ChatboxPreview::new()?;
        let window = VrcSlintPlatform::take_last_window().ok_or(RenderError::MissingWindowAdapter)?;
        let surface = OffscreenSurface::new(window, width, height);
        ui.window().show()?;
        Ok(Self { ui, surface })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offscreen_speak_and_translate_render_non_empty_frames() {
        let _ = VrcSlintPlatform::install();

        let mut speak = SpeakHudHost::new(960, 400).expect("create SpeakHudHost");
        let empty_frame = speak
            .surface
            .render_if_needed()
            .expect("first render should produce a frame")
            .to_vec();
        assert_eq!(empty_frame.len(), 960 * 400 * 4);
        assert!(empty_frame.iter().any(|&b| b != 0), "rendered frame should not be blank");

        // Second render with no changes should be skipped by dirty tracking.
        assert!(speak.surface.render_if_needed().is_none());

        // Marking a transient upload failure must re-emit the buffered frame once.
        speak.surface.mark_upload_failed();
        let retried = speak
            .surface
            .render_if_needed()
            .expect("retry after mark_upload_failed should re-emit buffer");
        assert_eq!(retried, empty_frame.as_slice());
        assert!(speak.surface.render_if_needed().is_none());

        // Dynamic CJK/Japanese/Cantonese text, mic name, status dot, and waveform bars must rasterize visibly.
        speak.ui.set_status_text("识别中".into());
        speak.ui.set_status_level(1);
        speak.ui.set_mic_name("Microphone (Yeti Nano)".into());
        speak.ui.set_vad_active(true);
        let bars = Rc::new(VecModel::from(vec![
            0.1f32, 0.3, 0.6, 0.9, 0.5, 0.2, 0.7, 1.0, 0.4, 0.2, 0.8, 0.6, 0.3, 0.1,
        ]));
        speak.ui.set_wave_bars(ModelRc::from(bars));
        speak.ui.set_preview_text("你好こんばんは係呀".into());
        speak.ui.set_char_count(9);
        let text_frame = speak
            .surface
            .render_if_needed()
            .expect("dynamic CJK text should trigger redraw");
        let diff_pixels = empty_frame
            .chunks_exact(4)
            .zip(text_frame.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            diff_pixels > 500,
            "expected dynamic CJK text to rasterize visibly (diff_pixels={diff_pixels})"
        );

        let mut translate = TranslateHudHost::new(960, 540).expect("create TranslateHudHost");
        let t_empty = translate
            .surface
            .render_if_needed()
            .expect("first translate render should produce a frame")
            .to_vec();
        assert_eq!(t_empty.len(), 960 * 540 * 4);
        assert!(t_empty.iter().any(|&b| b != 0));

        // Populated bilingual subtitle items with side-by-side speaker column must render visibly
        // and adapt cleanly when narrowed.
        let items = Rc::new(VecModel::from(vec![
            SubtitleItem {
                speaker_id: "S1".into(),
                speaker_color: Color::from_rgb_u8(56, 189, 248),
                source_lang: "ja".into(),
                original_text: "こんばんは！このワールドきれいですね。".into(),
                translated_text: "晚上好！这个世界真漂亮啊。".into(),
                is_final: true,
            },
            SubtitleItem {
                speaker_id: "S2".into(),
                speaker_color: Color::from_rgb_u8(251, 146, 60),
                source_lang: "yue".into(),
                original_text: "係呀，不如一陣間影張相啦！".into(),
                translated_text: "是啊，不如待会儿一起拍张照吧！".into(),
                is_final: true,
            },
        ]));
        translate.ui.set_items(ModelRc::from(items));
        let t_items = translate
            .surface
            .render_if_needed()
            .expect("setting subtitle items should trigger redraw");
        let t_diff = t_empty
            .chunks_exact(4)
            .zip(t_items.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            t_diff > 2000,
            "expected enlarged bilingual subtitle cards to render visibly (diff_pixels={t_diff})"
        );

        translate.surface.resize(520, 460);
        let t_narrow = translate
            .surface
            .render_if_needed()
            .expect("narrow translate resize should trigger redraw")
            .to_vec();
        assert_eq!(t_narrow.len(), 520 * 460 * 4);

        // Switching the rotating footer hint index must trigger a redraw with visible pixel changes.
        translate.ui.set_footer_hint_index(1);
        let t_hint2 = translate
            .surface
            .render_if_needed()
            .expect("switching footer_hint_index should trigger redraw")
            .to_vec();
        let hint_diff = t_narrow
            .chunks_exact(4)
            .zip(t_hint2.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            hint_diff > 100,
            "expected rotating footer hint text to change visibly (diff_pixels={hint_diff})"
        );

        // Showing and clearing error_detail in TranslateHud must switch the unified footer visibly.
        translate
            .ui
            .set_error_detail("鉴权失败（401）：Invalid API key".into());
        let t_err = translate
            .surface
            .render_if_needed()
            .expect("setting TranslateHud error_detail should trigger redraw")
            .to_vec();
        let t_err_diff = t_hint2
            .chunks_exact(4)
            .zip(t_err.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            t_err_diff > 200,
            "expected TranslateHud error_detail banner to render visibly (diff_pixels={t_err_diff})"
        );
        translate.ui.set_error_detail("".into());
        assert!(
            translate.surface.render_if_needed().is_some(),
            "clearing TranslateHud error_detail should revert footer to hint"
        );

        // Showing and clearing error_detail in SpeakHud must switch the unified footer visibly.
        let s_before_err = speak.surface.rgba_bytes().to_vec();
        speak
            .ui
            .set_error_detail("权限/余额异常（Arrearage）：Account overdue".into());
        let s_err = speak
            .surface
            .render_if_needed()
            .expect("setting SpeakHud error_detail should trigger redraw")
            .to_vec();
        let s_err_diff = s_before_err
            .chunks_exact(4)
            .zip(s_err.chunks_exact(4))
            .filter(|(a, b)| a != b)
            .count();
        assert!(
            s_err_diff > 200,
            "expected SpeakHud error_detail banner to render visibly (diff_pixels={s_err_diff})"
        );
        speak.ui.set_error_detail("".into());
        assert!(
            speak.surface.render_if_needed().is_some(),
            "clearing SpeakHud error_detail should revert footer to hint"
        );

        // Resizing must immediately request a redraw and adapt both right & bottom borders.
        speak.surface.resize(520, 460);
        let resized = speak
            .surface
            .render_if_needed()
            .expect("resize must trigger an immediate redraw");
        assert_eq!(resized.len(), 520 * 460 * 4);
        let right_mid_alpha = resized[(230 * 520 + 518) * 4 + 3];
        let bottom_mid_alpha = resized[(458 * 520 + 260) * 4 + 3];
        assert!(
            right_mid_alpha > 0 && bottom_mid_alpha > 0,
            "resized panel must reach right & bottom edges (right_a={right_mid_alpha}, bottom_a={bottom_mid_alpha})"
        );

        let mut settings = SettingsWindowHost::new(760, 600).expect("create SettingsWindowHost");
        settings
            .ui
            .set_config_path("C:\\Users\\demo\\AppData\\Roaming\\VRCMuteHelper\\config.json".into());
        let s_frame = settings
            .surface
            .render_if_needed()
            .expect("first settings render should produce a frame");
        assert_eq!(s_frame.len(), 760 * 600 * 4);
        assert!(s_frame.iter().any(|&b| b != 0));

        // Resizing SettingsWindow to an odd width/height must repaint cleanly at the new stride
        // with no black bottom/right margin and no stale-stride shearing.
        settings.surface.resize(917, 683);
        let s_resized = settings
            .surface
            .render_if_needed()
            .expect("settings resize must trigger a full redraw");
        assert_eq!(s_resized.len(), 917 * 683 * 4);
        let br_idx = ((683 - 2) * 917 + (917 - 2)) * 4;
        assert!(
            s_resized[br_idx + 3] == 255
                && (s_resized[br_idx] != 0 || s_resized[br_idx + 1] != 0 || s_resized[br_idx + 2] != 0),
            "resized settings window must fill entire new viewport cleanly"
        );

        // Switching to Tab 2 ("VR模式设置"), Tab 3 ("桌面模式设置"), and Tab 4 ("关于") must redraw cleanly.
        settings.ui.set_active_tab(3);
        let tab3_frame = settings
            .surface
            .render_if_needed()
            .expect("switching to Desktop Mode Settings tab should trigger redraw");
        assert_eq!(tab3_frame.len(), 917 * 683 * 4);

        settings.ui.set_active_tab(4);
        let tab4_frame = settings
            .surface
            .render_if_needed()
            .expect("switching to About tab should trigger redraw");
        assert_eq!(tab4_frame.len(), 917 * 683 * 4);
    }

    #[test]
    fn background_drag_touch_fires_only_on_empty_space_and_flickable_still_scrolls() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        // 1. SpeakHud: preview area triggers drag-surface-pressed; Close button does NOT.
        let mut speak = SpeakHudHost::new(840, 350).expect("create SpeakHudHost");
        let _ = speak.surface.render_if_needed();
        let speak_drag_hits = Rc::new(Cell::new(0u32));
        let speak_close_hits = Rc::new(Cell::new(0u32));
        {
            let d = Rc::clone(&speak_drag_hits);
            speak.ui.on_drag_surface_pressed(move || d.set(d.get() + 1));
        }
        {
            let c = Rc::clone(&speak_close_hits);
            speak.ui.on_close_clicked(move || c.set(c.get() + 1));
        }

        // Click in middle of preview text area (empty / non-interactive)
        speak.surface.inject_pointer_moved(420.0, 140.0);
        speak.surface.inject_pointer_pressed(420.0, 140.0);
        speak.surface.inject_pointer_released(420.0, 140.0);
        assert_eq!(speak_drag_hits.get(), 1, "empty preview area must trigger drag");
        assert_eq!(speak_close_hits.get(), 0);

        // Click on bottom-right "关闭" button
        speak.surface.inject_pointer_moved(760.0, 310.0);
        speak.surface.inject_pointer_pressed(760.0, 310.0);
        speak.surface.inject_pointer_released(760.0, 310.0);
        assert_eq!(speak_drag_hits.get(), 1, "clicking Close button must NOT trigger drag");
        assert_eq!(speak_close_hits.get(), 1, "Close button must still receive click");

        // 2. SettingsWindow: empty header/body background triggers drag; Tab button does NOT;
        //    and pointer wheel scrolling still works with `interactive: false`.
        let mut settings = SettingsWindowHost::new(840, 560).expect("create SettingsWindowHost");
        let _ = settings.surface.render_if_needed();
        let settings_drag_hits = Rc::new(Cell::new(0u32));
        {
            let d = Rc::clone(&settings_drag_hits);
            settings
                .ui
                .on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        // Click on brand header in left sidebar (non-interactive)
        settings.surface.inject_pointer_moved(80.0, 36.0);
        settings.surface.inject_pointer_pressed(80.0, 36.0);
        settings.surface.inject_pointer_released(80.0, 36.0);
        assert_eq!(settings_drag_hits.get(), 1, "empty settings sidebar header must trigger drag");

        // Click on empty gap between GroupBoxes inside Flickable body (right content pane)
        settings.surface.inject_pointer_moved(240.0, 146.0);
        settings.surface.inject_pointer_pressed(240.0, 146.0);
        settings.surface.inject_pointer_released(240.0, 146.0);
        assert_eq!(
            settings_drag_hits.get(),
            2,
            "empty space inside non-interactive Flickable body must trigger drag"
        );

        // Click on Sidebar Nav Item 1 ("音频设置") -> switches tab, does NOT trigger drag
        settings.surface.inject_pointer_moved(80.0, 144.0);
        settings.surface.inject_pointer_pressed(80.0, 144.0);
        settings.surface.inject_pointer_released(80.0, 144.0);
        assert_eq!(settings_drag_hits.get(), 2, "sidebar nav item must NOT trigger drag");
        assert_eq!(settings.ui.get_active_tab(), 1);

        // Switch back to Tab 0 (tall content > 560px) and verify PointerScrolled triggers scroll redraw
        settings.ui.set_active_tab(0);
        let before_scroll = settings
            .surface
            .render_if_needed()
            .expect("tab 0 redraw")
            .to_vec();
        settings.surface.inject_pointer_moved(400.0, 300.0);
        settings.surface.inject_pointer_scrolled(400.0, 300.0, 0.0, -120.0);
        let after_scroll = settings
            .surface
            .render_if_needed()
            .expect("PointerScrolled must still scroll Flickable when interactive=false");
        assert_ne!(before_scroll.as_slice(), after_scroll);
    }

    #[test]
    fn vr_speak_keyboard_drawer_renders_candidates_and_does_not_trigger_drag() {
        let _ = VrcSlintPlatform::install();
        let mut speak = SpeakHudHost::new(840, 692).expect("create expanded VR SpeakHudHost");
        speak.ui.set_vr_mode(true);
        speak.ui.set_editable_mode(true);
        speak.ui.set_vr_keyboard_open(true);
        speak.ui.set_vr_ime_badge("中".into());
        speak.ui.set_vr_ime_native(true);
        let cands = Rc::new(VecModel::from(vec![
            SharedString::from("你好"),
            SharedString::from("拟好"),
            SharedString::from("泥嚎"),
        ]));
        speak.ui.set_vr_candidates(ModelRc::from(cands));
        speak.ui.set_vr_candidate_selected(0);

        let drag_hits = Rc::new(std::cell::Cell::new(0usize));
        {
            let d = Rc::clone(&drag_hits);
            speak.ui.on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        let frame = speak
            .surface
            .render_if_needed()
            .expect("expanded VR Speak HUD must render");
        assert!(frame.iter().any(|&b| b != 0));

        // Clicking inside the keyboard drawer region (lower half) must NEVER start dragging the window
        speak.surface.inject_pointer_moved(420.0, 520.0);
        speak.surface.inject_pointer_pressed(420.0, 520.0);
        speak.surface.inject_pointer_released(420.0, 520.0);
        assert_eq!(drag_hits.get(), 0, "VR keyboard drawer must absorb clicks and not drag HUD");

        // Clicking on the symbol layer should also render cleanly
        speak.ui.set_vr_kb_symbol_layer(true);
        let sym_frame = speak
            .surface
            .render_if_needed()
            .expect("VR symbol layer must redraw");
        assert!(sym_frame.iter().any(|&b| b != 0));
    }

    /// Bug #13: At the minimum allowed VR Speak HUD width (440px), the right-aligned
    /// "仅发送译文到VRC" toggle must fit inside the panel's right inner margin (`width - 16px`)
    /// rather than overflowing and getting clipped off the right edge.
    #[test]
    fn narrow_speak_hud_keeps_send_translation_only_toggle_unclipped() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        // Measure the horizontal clickable span [min_x, max_x] of "仅发送译文到VRC" at a given width.
        let measure_toggle_span = |width: u32, height: u32| -> Option<(f32, f32)> {
            let mut speak = SpeakHudHost::new(width, height).expect("create SpeakHudHost");
            let _ = speak.surface.render_if_needed();
            let hits = Rc::new(Cell::new(0u32));
            {
                let h = Rc::clone(&hits);
                speak.ui.on_toggle_send_translation_only(move || h.set(h.get() + 1));
            }
            let mut found_y = None;
            let mut y = 180.0_f32;
            while y <= 290.0 && found_y.is_none() {
                let mut x = 16.0_f32;
                while x <= (width as f32) - 4.0 {
                    let before = hits.get();
                    speak.surface.inject_pointer_moved(x, y);
                    speak.surface.inject_pointer_pressed(x, y);
                    speak.surface.inject_pointer_released(x, y);
                    if hits.get() > before {
                        found_y = Some(y);
                        break;
                    }
                    x += 12.0;
                }
                y += 10.0;
            }
            let row_y = found_y?;
            let mut min_x = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut x = 0.0_f32;
            while x <= (width as f32) - 1.0 {
                let before = hits.get();
                speak.surface.inject_pointer_moved(x, row_y);
                speak.surface.inject_pointer_pressed(x, row_y);
                speak.surface.inject_pointer_released(x, row_y);
                if hits.get() > before {
                    min_x = min_x.min(x);
                    max_x = max_x.max(x);
                }
                x += 2.0;
            }
            Some((min_x, max_x))
        };

        let (wide_min, wide_max) = measure_toggle_span(840, 350)
            .expect("sanity check failed: toggle should be clickable at default 840x350 width");
        let full_width = wide_max - wide_min;
        assert!(
            wide_max <= 840.0 - 14.0,
            "at 840px width toggle should sit inside right padding, got [{wide_min}..{wide_max}]"
        );

        let (narrow_min, narrow_max) = measure_toggle_span(440, 350)
            .expect("\"仅发送译文到VRC\" toggle was completely clipped out at 440px width");
        let narrow_width = narrow_max - narrow_min;
        assert!(
            narrow_max <= 440.0 - 14.0 && narrow_width >= full_width * 0.85,
            "\"仅发送译文到VRC\" toggle overflowed/clipped at 440px width: span=[{narrow_min}..{narrow_max}] (visible_w={narrow_width:.1}px vs full_w={full_width:.1}px)"
        );
    }

    #[test]
    fn hud_header_drag_zone_tracks_live_button_edges_without_overlap() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        // 1. SpeakHud: drag zone stops cleanly at `lock-btn` left edge and adapts on resize.
        let mut speak = SpeakHudHost::new(840, 350).expect("create SpeakHudHost");
        let _ = speak.surface.render_if_needed();
        let speak_drag_hits = Rc::new(Cell::new(0u32));
        let speak_lock_hits = Rc::new(Cell::new(0u32));
        {
            let d = Rc::clone(&speak_drag_hits);
            speak.ui.on_drag_surface_pressed(move || d.set(d.get() + 1));
        }
        {
            let l = Rc::clone(&speak_lock_hits);
            speak.ui.on_toggle_lock(move || l.set(l.get() + 1));
        }

        let sx = speak.ui.get_header_drag_x();
        let sy = speak.ui.get_header_drag_y();
        let sw = speak.ui.get_header_drag_width();
        let sh = speak.ui.get_header_drag_height();
        let s_mid_y = sy + sh * 0.5;
        assert!(sw > 200.0 && sh >= 40.0, "Speak header drag rect invalid: ({sx}, {sy}, {sw}, {sh})");
        assert!(
            (sx + sw - speak.ui.get_lock_btn_x()).abs() <= 1.0,
            "Speak header drag zone right edge ({}) must align with lock-btn left edge ({})",
            sx + sw,
            speak.ui.get_lock_btn_x()
        );

        // 2px inside right edge of drag zone -> triggers drag, NOT lock button.
        speak.surface.inject_pointer_moved(sx + sw - 2.0, s_mid_y);
        speak.surface.inject_pointer_pressed(sx + sw - 2.0, s_mid_y);
        speak.surface.inject_pointer_released(sx + sw - 2.0, s_mid_y);
        assert_eq!(speak_drag_hits.get(), 1);
        assert_eq!(speak_lock_hits.get(), 0);

        // 2px past right edge of drag zone -> hits lock button, NOT drag.
        speak.surface.inject_pointer_moved(sx + sw + 2.0, s_mid_y);
        speak.surface.inject_pointer_pressed(sx + sw + 2.0, s_mid_y);
        speak.surface.inject_pointer_released(sx + sw + 2.0, s_mid_y);
        assert_eq!(speak_drag_hits.get(), 1);
        assert_eq!(speak_lock_hits.get(), 1);

        // Resizing narrows the drag zone dynamically while keeping it aligned to lock-btn.
        speak.surface.resize(560, 230);
        let _ = speak.surface.render_if_needed();
        let sw_narrow = speak.ui.get_header_drag_width();
        assert!(sw_narrow < sw && sw_narrow > 100.0);
        assert!((speak.ui.get_header_drag_x() + sw_narrow - speak.ui.get_lock_btn_x()).abs() <= 1.0);

        // 2. TranslateHud: drag zone stops cleanly before the leftmost action button ("原文").
        let mut tr = TranslateHudHost::new(960, 540).expect("create TranslateHudHost");
        let _ = tr.surface.render_if_needed();
        let tr_drag_hits = Rc::new(Cell::new(0u32));
        let tr_orig_hits = Rc::new(Cell::new(0u32));
        {
            let d = Rc::clone(&tr_drag_hits);
            tr.ui.on_drag_surface_pressed(move || d.set(d.get() + 1));
        }
        {
            let o = Rc::clone(&tr_orig_hits);
            tr.ui.on_toggle_show_original(move || o.set(o.get() + 1));
        }

        let tx = tr.ui.get_header_drag_x();
        let ty = tr.ui.get_header_drag_y();
        let tw = tr.ui.get_header_drag_width();
        let th = tr.ui.get_header_drag_height();
        let t_mid_y = ty + th * 0.5;
        assert!(tw > 200.0 && th >= 40.0, "Translate header drag rect invalid: ({tx}, {ty}, {tw}, {th})");

        // 2px inside right edge -> drags window, does NOT toggle "原文".
        tr.surface.inject_pointer_moved(tx + tw - 2.0, t_mid_y);
        tr.surface.inject_pointer_pressed(tx + tw - 2.0, t_mid_y);
        tr.surface.inject_pointer_released(tx + tw - 2.0, t_mid_y);
        assert_eq!(tr_drag_hits.get(), 1);
        assert_eq!(tr_orig_hits.get(), 0);

        // 2px past right edge -> toggles "原文", does NOT drag window.
        tr.surface.inject_pointer_moved(tx + tw + 2.0, t_mid_y);
        tr.surface.inject_pointer_pressed(tx + tw + 2.0, t_mid_y);
        tr.surface.inject_pointer_released(tx + tw + 2.0, t_mid_y);
        assert_eq!(tr_drag_hits.get(), 1);
        assert_eq!(tr_orig_hits.get(), 1);
    }

    #[test]
    fn material_checkbox_in_vertical_layout_only_absorbs_clicks_over_box_and_label() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        let mut settings = SettingsWindowHost::new(840, 720).expect("create SettingsWindowHost");
        settings.ui.set_active_tab(2); // VR page with MaterialCheckBox inside VerticalLayout
        let _ = settings.surface.render_if_needed();

        let toggle_hits = Rc::new(Cell::new(0u32));
        let drag_hits = Rc::new(Cell::new(0u32));
        {
            let t = Rc::clone(&toggle_hits);
            settings
                .ui
                .on_toggle_vr_keyboard_default_open(move || t.set(t.get() + 1));
        }
        {
            let d = Rc::clone(&drag_hits);
            settings
                .ui
                .on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        // Locate the checkbox row vertically by scanning along x = 250px (inside the checkbox box+label).
        let mut checkbox_y = None;
        let mut y = 220.0_f32;
        while y <= 380.0 {
            let before = toggle_hits.get();
            settings.surface.inject_pointer_moved(250.0, y);
            settings.surface.inject_pointer_pressed(250.0, y);
            settings.surface.inject_pointer_released(250.0, y);
            if toggle_hits.get() > before {
                checkbox_y = Some(y);
                break;
            }
            y += 8.0;
        }
        let cb_y = checkbox_y.expect("should find MaterialCheckBox hit row on VR settings page");

        // Clicking on the checkbox itself toggles it and does not drag.
        let drag_before_cb = drag_hits.get();
        let toggle_before_cb = toggle_hits.get();
        settings.surface.inject_pointer_moved(250.0, cb_y);
        settings.surface.inject_pointer_pressed(250.0, cb_y);
        settings.surface.inject_pointer_released(250.0, cb_y);
        assert_eq!(toggle_hits.get(), toggle_before_cb + 1);
        assert_eq!(drag_hits.get(), drag_before_cb);

        // Clicking empty background far to the right of the checkbox label must NOT toggle it
        // and must fall through to `bg-drag-touch` for VR panel dragging.
        let drag_before_empty = drag_hits.get();
        let toggle_before_empty = toggle_hits.get();
        settings.surface.inject_pointer_moved(760.0, cb_y);
        settings.surface.inject_pointer_pressed(760.0, cb_y);
        settings.surface.inject_pointer_released(760.0, cb_y);
        assert_eq!(
            toggle_hits.get(),
            toggle_before_empty,
            "clicking empty space right of MaterialCheckBox must not toggle it"
        );
        assert_eq!(
            drag_hits.get(),
            drag_before_empty + 1,
            "empty space right of MaterialCheckBox must allow VR drag-surface-pressed"
        );
    }

    #[test]
    fn settings_config_footer_button_shows_tooltip_on_hover_and_fires_open_callback() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        let mut settings = SettingsWindowHost::new(840, 720).expect("create SettingsWindowHost");
        settings
            .ui
            .set_config_path("C:\\Users\\demo\\AppData\\Roaming\\VRCMuteHelper\\config.json".into());
        let before = settings
            .surface
            .render_if_needed()
            .expect("initial render")
            .to_vec();

        let open_hits = Rc::new(Cell::new(0u32));
        let drag_hits = Rc::new(Cell::new(0u32));
        {
            let o = Rc::clone(&open_hits);
            settings
                .ui
                .on_open_config_dir_clicked(move || o.set(o.get() + 1));
        }
        {
            let d = Rc::clone(&drag_hits);
            settings
                .ui
                .on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        // Hover bottom-left "打开配置目录" button (x=94, y=688 in 840x720 window).
        settings.surface.inject_pointer_moved(94.0, 688.0);
        let hovered = settings
            .surface
            .render_if_needed()
            .expect("hovering config button should render full-path tooltip");
        assert_ne!(before.as_slice(), hovered);

        // Clicking triggers `open-config-dir-clicked` and does NOT trigger `drag-surface-pressed`.
        settings.surface.inject_pointer_pressed(94.0, 688.0);
        settings.surface.inject_pointer_released(94.0, 688.0);
        assert_eq!(open_hits.get(), 1);
        assert_eq!(drag_hits.get(), 0);
    }

    #[test]
    fn settings_about_tab_switches_from_last_sidebar_item_cancels_recording_and_copies_qq_group() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        let mut settings = SettingsWindowHost::new(840, 720).expect("create SettingsWindowHost");
        settings.ui.set_active_tab(3);
        settings.ui.set_desktop_recording_slot(1);
        let _ = settings.surface.render_if_needed();

        let cancel_slot = Rc::new(Cell::new(99i32));
        let copy_hits = Rc::new(Cell::new(0u32));
        let drag_hits = Rc::new(Cell::new(0u32));
        {
            let slot = Rc::clone(&cancel_slot);
            settings.ui.on_start_hotkey_record(move |s| slot.set(s));
        }
        {
            let c = Rc::clone(&copy_hits);
            settings
                .ui
                .on_copy_qq_group_clicked(move || c.set(c.get() + 1));
        }
        {
            let d = Rc::clone(&drag_hits);
            settings
                .ui
                .on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        // Click directly on the 6th sidebar nav item ("关于"):
        // Tab 1 center is at y = 144px and each SidebarNavItem is 44px tall, so "关于" sits at ~320px.
        settings.surface.inject_pointer_moved(80.0, 320.0);
        settings.surface.inject_pointer_pressed(80.0, 320.0);
        settings.surface.inject_pointer_released(80.0, 320.0);
        assert_eq!(
            settings.ui.get_active_tab(),
            4,
            "clicking last sidebar nav item should directly activate About tab (4)"
        );
        assert_eq!(cancel_slot.get(), -1, "switching to About tab must cancel active hotkey recording");
        assert_eq!(drag_hits.get(), 0, "sidebar nav click must not trigger VR drag");

        let about_frame = settings
            .surface
            .render_if_needed()
            .expect("About tab should render cleanly");
        assert!(about_frame.iter().any(|&b| b != 0));

        // Click the rendered "复制群号" button on the right side of the card via pointer events
        // and confirm it fires `copy-qq-group-clicked` without leaking to `drag-surface-pressed`.
        let mut clicked_copy_btn = false;
        let mut y = 100.0_f32;
        while y <= 170.0 && !clicked_copy_btn {
            let mut x = 680.0_f32;
            while x <= 770.0 {
                let before_copy = copy_hits.get();
                let before_drag = drag_hits.get();
                settings.surface.inject_pointer_moved(x, y);
                settings.surface.inject_pointer_pressed(x, y);
                settings.surface.inject_pointer_released(x, y);
                if copy_hits.get() > before_copy {
                    assert_eq!(
                        drag_hits.get(),
                        before_drag,
                        "clicking copy button must not trigger VR drag"
                    );
                    clicked_copy_btn = true;
                    break;
                }
                x += 24.0;
            }
            y += 14.0;
        }
        assert!(clicked_copy_btn, "rendered copy QQ group button should be clickable");

        // Clicking empty space below the About card must still fall through to VR panel drag.
        let drag_before_empty = drag_hits.get();
        settings.surface.inject_pointer_moved(500.0, 400.0);
        settings.surface.inject_pointer_pressed(500.0, 400.0);
        settings.surface.inject_pointer_released(500.0, 400.0);
        assert_eq!(
            drag_hits.get(),
            drag_before_empty + 1,
            "empty space on About tab must still allow VR drag-surface-pressed"
        );
    }

    #[test]
    fn vr_and_desktop_auto_open_huds_checkboxes_default_checked_and_are_clickable_at_bottom() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        let mut settings = SettingsWindowHost::new(840, 720).expect("create SettingsWindowHost");
        assert!(
            settings.ui.get_vr_auto_open_huds(),
            "VR startup auto-open HUDs checkbox must default to checked"
        );
        assert!(
            settings.ui.get_desktop_auto_open_huds(),
            "Desktop startup auto-open HUDs checkbox must default to checked"
        );

        let vr_hits = Rc::new(Cell::new(0u32));
        let desktop_hits = Rc::new(Cell::new(0u32));
        let drag_hits = Rc::new(Cell::new(0u32));
        {
            let h = Rc::clone(&vr_hits);
            settings
                .ui
                .on_toggle_vr_auto_open_huds(move || h.set(h.get() + 1));
        }
        {
            let h = Rc::clone(&desktop_hits);
            settings
                .ui
                .on_toggle_desktop_auto_open_huds(move || h.set(h.get() + 1));
        }
        {
            let d = Rc::clone(&drag_hits);
            settings
                .ui
                .on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        // Helper: scroll the current settings tab to the bottom, locate the rendered checkbox row
        // near the bottom of the body pane via real pointer clicks at x = 260px, verify clicking
        // the checkbox never leaks to `drag-surface-pressed`, and verify empty space at x = 760px
        // on the same row still falls through to VR panel dragging.
        let verify_bottom_checkbox = |settings: &mut SettingsWindowHost,
                                      tab: i32,
                                      hits: &Cell<u32>,
                                      drag_hits: &Cell<u32>,
                                      tab_name: &str| {
            settings.ui.set_active_tab(tab);
            let _ = settings.surface.render_if_needed();
            settings
                .surface
                .inject_pointer_scrolled(500.0, 360.0, 0.0, -2000.0);
            let _ = settings.surface.render_if_needed();

            let mut found_y = None;
            let mut y = 520.0_f32;
            while y <= 640.0 {
                let before_hits = hits.get();
                let before_drag = drag_hits.get();
                settings.surface.inject_pointer_moved(260.0, y);
                settings.surface.inject_pointer_pressed(260.0, y);
                settings.surface.inject_pointer_released(260.0, y);
                if hits.get() > before_hits {
                    assert_eq!(
                        drag_hits.get(),
                        before_drag,
                        "{tab_name}: clicking startup auto-open checkbox must not trigger VR drag"
                    );
                    found_y = Some(y);
                    break;
                }
                y += 10.0;
            }
            let cb_y = found_y.unwrap_or_else(|| {
                panic!("{tab_name}: startup auto-open checkbox was not clickable after scrolling to bottom")
            });

            let hits_before_empty = hits.get();
            let drag_before_empty = drag_hits.get();
            settings.surface.inject_pointer_moved(760.0, cb_y);
            settings.surface.inject_pointer_pressed(760.0, cb_y);
            settings.surface.inject_pointer_released(760.0, cb_y);
            assert_eq!(
                hits.get(),
                hits_before_empty,
                "{tab_name}: clicking empty space right of checkbox must not toggle it"
            );
            assert_eq!(
                drag_hits.get(),
                drag_before_empty + 1,
                "{tab_name}: empty space right of checkbox must still allow VR drag-surface-pressed"
            );
        };

        verify_bottom_checkbox(&mut settings, 2, &vr_hits, &drag_hits, "VR settings tab");
        verify_bottom_checkbox(
            &mut settings,
            3,
            &desktop_hits,
            &drag_hits,
            "Desktop settings tab",
        );
    }

    #[test]
    fn translate_hud_wheel_scroll_scrollbar_jump_to_bottom_and_drag_passthrough() {
        use std::cell::Cell;
        let _ = VrcSlintPlatform::install();

        let mut host = TranslateHudHost::new(960, 540).expect("create TranslateHudHost");
        let drag_hits = Rc::new(Cell::new(0u32));
        {
            let d = Rc::clone(&drag_hits);
            host.ui.on_drag_surface_pressed(move || d.set(d.get() + 1));
        }

        let make_items = |count: usize| -> Rc<VecModel<SubtitleItem>> {
            Rc::new(VecModel::from(
                (0..count)
                    .map(|i| SubtitleItem {
                        speaker_id: format!("S{}", (i % 3) + 1).into(),
                        speaker_color: Color::from_rgb_u8(0x38, 0xbd, 0xf8),
                        source_lang: "en".into(),
                        original_text: format!("Original line #{i} with enough text to render clearly.").into(),
                        translated_text: format!("第 {i} 条翻译字幕内容。").into(),
                        is_final: true,
                    })
                    .collect::<Vec<_>>(),
            ))
        };

        // 1) Non-overflowing list: wheel events stay clamped at 0.
        host.ui.set_items(make_items(2).into());
        let _ = host.surface.render_if_needed();
        host.surface.inject_pointer_scrolled(400.0, 260.0, 0.0, 120.0);
        let _ = host.surface.render_if_needed();
        assert_eq!(host.ui.get_scroll_from_bottom(), 0.0);

        // 2) Overflowing list: upward wheel (positive delta_y) scrolls up, clamps at max,
        //    and downward wheel scrolls back toward 0.
        host.ui.set_items(make_items(12).into());
        let _ = host.surface.render_if_needed();
        assert_eq!(host.ui.get_scroll_from_bottom(), 0.0);

        host.surface.inject_pointer_scrolled(400.0, 260.0, 0.0, 160.0);
        let _ = host.surface.render_if_needed();
        let after_up = host.ui.get_scroll_from_bottom();
        assert!(
            (after_up - 160.0).abs() < 1.0,
            "expected ~160px upward scroll, got {after_up}"
        );

        host.surface.inject_pointer_scrolled(400.0, 260.0, 0.0, 10_000.0);
        let _ = host.surface.render_if_needed();
        let clamped_top = host.ui.get_scroll_from_bottom();
        assert!(
            clamped_top > after_up && clamped_top < 5000.0,
            "scroll must clamp to max-scroll, got {clamped_top}"
        );

        // 3) Left-pressing a subtitle card still triggers drag-surface-pressed for window moving.
        let drag_before = drag_hits.get();
        host.surface.inject_pointer_moved(300.0, 260.0);
        host.surface.inject_pointer_pressed(300.0, 260.0);
        host.surface.inject_pointer_released(300.0, 260.0);
        assert_eq!(
            drag_hits.get(),
            drag_before + 1,
            "pressing subtitle list area must preserve window drag-move"
        );

        // 4) Clicking the right-edge scrollbar track moves scroll position without triggering window drag.
        let drag_before_sb = drag_hits.get();
        host.surface.inject_pointer_moved(944.0, 260.0);
        host.surface.inject_pointer_pressed(944.0, 260.0);
        host.surface.inject_pointer_released(944.0, 260.0);
        let _ = host.surface.render_if_needed();
        assert_eq!(
            drag_hits.get(),
            drag_before_sb,
            "interacting with scrollbar must not trigger window drag"
        );
        let after_sb = host.ui.get_scroll_from_bottom();
        assert!(
            after_sb > 12.0 && after_sb < clamped_top,
            "clicking middle of scrollbar should move between bottom and top, got {after_sb} (top={clamped_top})"
        );

        // 5) Clicking the floating jump-to-bottom button resets scroll_from_bottom to 0 without dragging.
        // Viewport bottom is ~510px (540 - 10 padding - ~20 footer); button sits at bottom-right (x≈870, y≈478).
        let mut jumped = false;
        for y in (455..=505).step_by(5) {
            let drag_before_step = drag_hits.get();
            host.surface.inject_pointer_moved(870.0, y as f32);
            host.surface.inject_pointer_pressed(870.0, y as f32);
            host.surface.inject_pointer_released(870.0, y as f32);
            let _ = host.surface.render_if_needed();
            if host.ui.get_scroll_from_bottom() == 0.0 {
                assert_eq!(
                    drag_hits.get(),
                    drag_before_step,
                    "clicking jump-to-bottom pill must not trigger window drag"
                );
                jumped = true;
                break;
            }
        }
        assert!(jumped, "floating jump-to-bottom pill must reset scroll_from_bottom to 0");

        // 6) Downward wheel below 0 stays clamped at 0.
        host.surface.inject_pointer_scrolled(400.0, 260.0, 0.0, -200.0);
        let _ = host.surface.render_if_needed();
        assert_eq!(host.ui.get_scroll_from_bottom(), 0.0);

        // 7) Clearing items (or shrinking below viewport) resets stale scroll_from_bottom to 0
        //    so subsequent overflow stays pinned to the latest subtitle.
        host.surface.inject_pointer_scrolled(400.0, 260.0, 0.0, 240.0);
        let _ = host.surface.render_if_needed();
        assert!(host.ui.get_scroll_from_bottom() > 100.0);
        host.ui.set_items(make_items(0).into());
        let _ = host.surface.render_if_needed();
        assert_eq!(
            host.ui.get_scroll_from_bottom(),
            0.0,
            "clearing items must reset stale scroll_from_bottom"
        );
        host.ui.set_items(make_items(12).into());
        let _ = host.surface.render_if_needed();
        assert_eq!(
            host.ui.get_scroll_from_bottom(),
            0.0,
            "new overflowing items after clear must stay pinned to bottom"
        );
    }
}
