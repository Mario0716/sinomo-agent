//! Local QR presentation and capture. A scan supplies the ordinary cluster join review.
use super::*;
use crate::native_picker::{NativePickerKind, NativePickerOutcome, run_picker};
use crate::ui::files_thumbnail::{THUMBNAIL_MAX_SOURCE_BYTES, decode_raster_image};
use image::{GrayImage, Luma};
use qrcodegen::{QrCode, QrCodeEcc};
use sinomo_runtime::cluster::{SINOMO_JOIN_URI_PREFIX, decode_cluster_join_invite};
use sinomo_video::NativeVideoSurface;
use std::io::Read;
use std::sync::atomic::AtomicBool;
use sui::{ImageSource, RegisteredImage, SemanticsNode};

const FRAME_READY: sui::CommandKey<()> = sui::CommandKey::new("sinomo.invitation.camera-frame");

fn encode(uri: &str) -> Result<GrayImage, String> {
    let code = QrCode::encode_text(uri, QrCodeEcc::Low)
        .map_err(|_| "This invitation is too long for a QR code. Use the join link.".to_string())?;
    // Four light modules around all four sides, including on a dark app theme.
    let side = (code.size() as u32 + 8) * 6;
    Ok(GrayImage::from_fn(side, side, |x, y| {
        let dark = code.get_module((x / 6) as i32 - 4, (y / 6) as i32 - 4);
        Luma([if dark { 0 } else { 255 }])
    }))
}

fn invitation_in(decoder: &mut quircs::Quirc, image: &GrayImage) -> Result<Option<String>, String> {
    let mut other_code = false;
    for code in decoder
        .identify(image.width() as usize, image.height() as usize, image)
        .flatten()
    {
        let Ok(data) = code.decode() else { continue };
        other_code = true;
        if let Ok(uri) = String::from_utf8(data.payload)
            && uri.starts_with(SINOMO_JOIN_URI_PREFIX)
            && decode_cluster_join_invite(&uri).is_ok()
        {
            return Ok(Some(uri));
        }
    }
    if other_code {
        Err("The QR code does not contain a valid Sinomo invitation link.".into())
    } else {
        Ok(None)
    }
}

fn read_image(path: &std::path::Path) -> Result<String, String> {
    let file = std::fs::File::open(path).map_err(|e| format!("Cannot open image: {e}"))?;
    let mut bytes = Vec::new();
    file.take(THUMBNAIL_MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Cannot read image: {e}"))?;
    if bytes.len() as u64 > THUMBNAIL_MAX_SOURCE_BYTES {
        return Err("Choose an image smaller than 32 MiB.".into());
    }
    let decoded = decode_raster_image(&bytes)?;
    // Bound the QR detector's per-pixel working memory on phone photos.
    let gray = if decoded.width().max(decoded.height()) > 2400 {
        decoded.thumbnail(2400, 2400).into_luma8()
    } else {
        decoded.into_luma8()
    };
    invitation_in(&mut quircs::Quirc::default(), &gray)?
        .ok_or_else(|| "No readable QR code found in the image.".into())
}

enum Action {
    Camera(Arc<NativeVideoSurface>),
    ChooseImage,
    Save(Arc<GrayImage>),
}

enum Outcome {
    Invitation(String),
    Saved,
    Cancelled,
}

pub(super) struct Task {
    result: Receiver<Result<Outcome, String>>,
    stop: Arc<AtomicBool>,
    surface: Option<Arc<NativeVideoSurface>>,
}

impl Task {
    pub(super) fn scanning(&self) -> bool {
        self.surface.is_some()
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

fn scan_camera(
    data_dir: &SinomoDataDir,
    stop: &AtomicBool,
    surface: &NativeVideoSurface,
    waker: Option<&sui::UiHandle>,
) -> Result<Outcome, String> {
    #[cfg(target_os = "android")]
    let device = {
        let _ = data_dir;
        crate::android_media::request("camera")?;
        // Permission can arrive just before the Activity regains focus.
        crate::mobile_runtime::wait_until_interactive_blocking();
        Some("android:camera:back".into())
    };
    #[cfg(not(target_os = "android"))]
    let device = crate::backend::app_config::load_media_preferences(data_dir)
        .camera
        .map(|camera| camera.native_id);

    if stop.load(Ordering::Acquire) {
        return Ok(Outcome::Cancelled);
    }
    let camera =
        sinomo_video::start_native_camera_capture(sinomo_video::NativeVideoCaptureConfig {
            device,
            width: 1280,
            height: 720,
            frame_interval_ms: 125,
        })
        .map_err(|e| e.to_string())?;
    let mut decoder = quircs::Quirc::default();
    let mut next_frame = Instant::now();
    while !stop.load(Ordering::Acquire) && crate::mobile_runtime::interactive() {
        let sample = camera
            .recv_sample_timeout(Duration::from_millis(125))
            .map_err(|e| e.to_string())?;
        let Some(sample) = sample else { continue };
        if Instant::now() < next_frame {
            continue;
        }
        next_frame = Instant::now() + Duration::from_millis(125);
        let frame = surface.publish_sample(&sample).map_err(|e| e.to_string())?;
        if let Some(waker) = waker {
            waker.broadcast_application(FRAME_READY, ());
        }
        if let Some(uri) =
            invitation_in_frame(&mut decoder, frame.width, frame.height, &frame.rgba)?
        {
            return Ok(Outcome::Invitation(uri));
        }
    }
    Ok(Outcome::Cancelled)
}

fn invitation_in_frame(
    decoder: &mut quircs::Quirc,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<Option<String>, String> {
    let image = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(width, height, rgba)
        .ok_or("Invalid camera frame")?;
    invitation_in(decoder, &image::imageops::grayscale(&image))
}

fn choose_image() -> Result<Outcome, String> {
    match run_picker(NativePickerKind::OneImage, "Choose an invitation QR image") {
        NativePickerOutcome::Selected(paths) => {
            let path = paths.first().ok_or("No image selected")?;
            let result = read_image(path);
            #[cfg(all(target_os = "android", not(feature = "desktop")))]
            {
                // The document picker copied the image into its own private cache directory.
                let _ = std::fs::remove_file(path);
                if let Some(dir) = path.parent() {
                    let _ = std::fs::remove_dir(dir);
                }
            }
            result.map(Outcome::Invitation)
        }
        NativePickerOutcome::Cancelled => Ok(Outcome::Cancelled),
        NativePickerOutcome::Failed(error) => Err(error),
    }
}

fn png_bytes(image: &GrayImage) -> Result<Vec<u8>, String> {
    use image::ImageEncoder;
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image,
            image.width(),
            image.height(),
            image::ExtendedColorType::L8,
        )
        .map_err(|e| format!("Cannot encode QR image: {e}"))?;
    Ok(bytes)
}

#[cfg(feature = "desktop")]
fn save(image: &GrayImage) -> Result<Outcome, String> {
    let Some(path) = rfd::FileDialog::new()
        .set_title("Save invitation QR code")
        .add_filter("PNG image", &["png"])
        .set_file_name("sinomo-invitation.png")
        .save_file()
    else {
        return Ok(Outcome::Cancelled);
    };
    std::fs::write(path, png_bytes(image)?).map_err(|e| format!("Cannot save QR image: {e}"))?;
    Ok(Outcome::Saved)
}

#[cfg(all(target_os = "android", not(feature = "desktop")))]
fn save(image: &GrayImage) -> Result<Outcome, String> {
    match crate::android_media::request_with_bytes("save-invitation-png", &png_bytes(image)?)?
        .as_str()
    {
        "ok" => Ok(Outcome::Saved),
        "cancelled" => Ok(Outcome::Cancelled),
        _ => Err("Unexpected response from the document picker.".into()),
    }
}

#[cfg(not(any(target_os = "android", feature = "desktop")))]
fn save(_: &GrayImage) -> Result<Outcome, String> {
    Err("Image saving is unavailable on this platform.".into())
}

fn start(shared: &Shared, action: Action) {
    let waker = shared.borrow().waker.clone();
    let mut state = shared.settings_mut();
    if state.qr_task.is_some() || state.domain_pending(SettingsOperationDomain::Cluster) {
        return;
    }
    if !matches!(action, Action::Save(_)) {
        state.join_confirming = false;
    }
    let (status, surface) = match &action {
        Action::Camera(surface) => (
            "Point the camera at the invitation QR code.",
            Some(surface.clone()),
        ),
        Action::ChooseImage => ("Choose an invitation QR image.", None),
        Action::Save(_) => ("Saving QR image…", None),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let data_dir = state.data_dir.clone();
    let (tx, result) = mpsc::channel();
    let worker = thread::Builder::new()
        .name("sinomo-invitation-qr".into())
        .spawn(move || {
            // Platform dialogs and camera drivers can unwind. Always wake the UI to release the task.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match action {
                Action::Camera(surface) => {
                    scan_camera(&data_dir, &worker_stop, &surface, waker.as_ref())
                }
                Action::ChooseImage => choose_image(),
                Action::Save(image) => save(&image),
            }))
            .unwrap_or_else(|_| Err("The QR operation closed unexpectedly. Try again.".into()));
            let _ = tx.send(outcome);
            if let Some(waker) = waker {
                waker.wake();
            }
        });
    match worker {
        Ok(_) => {
            state.qr_task = Some(Task {
                result,
                stop,
                surface,
            });
            state.set_cluster_action_status(status);
        }
        Err(e) => state.set_cluster_action_error(format!("Cannot start QR operation: {e}")),
    }
}

pub(super) fn pump(shared: &Shared) -> bool {
    let result = {
        let state = shared.settings();
        let Some(task) = &state.qr_task else {
            return false;
        };
        task.result.try_recv()
    };
    let outcome = match result {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Empty) => return false,
        Err(mpsc::TryRecvError::Disconnected) => Err("QR operation interrupted.".into()),
    };
    let mut state = shared.settings_mut();
    state.cancel_invitation_qr();
    match outcome {
        Ok(Outcome::Invitation(uri)) => {
            state.set_join_invite(uri);
            state.confirm_join_cluster();
        }
        Ok(Outcome::Saved) => state.set_cluster_action_status("QR image saved"),
        Ok(Outcome::Cancelled) => {}
        Err(error) => state.set_cluster_action_error(error),
    }
    true
}

// Widget-owned image handles release invitation and camera pixels when the widget is removed.
enum Picture {
    Code(Arc<GrayImage>),
    Camera(Arc<NativeVideoSurface>),
}

struct Preview {
    picture: Picture,
    revision: Cell<Option<u64>>,
}

impl Preview {
    fn new(picture: Picture) -> Self {
        Self {
            picture,
            revision: Cell::new(None),
        }
    }
    fn draw(
        &self,
        ctx: &mut PaintCtx,
        width: u32,
        height: u32,
        revision: u64,
        rgba: impl FnOnce() -> Vec<u8>,
    ) {
        let handle = ctx.widget_image_handle(0);
        if !ctx.image_registered(handle) || self.revision.get() != Some(revision) {
            let Ok(image) = RegisteredImage::from_rgba8(width, height, rgba()) else {
                return;
            };
            ctx.register_image(handle, image);
            self.revision.set(Some(revision));
        }
        let bounds = ctx.bounds();
        let scale = (bounds.width() / width as f32).min(bounds.height() / height as f32);
        let (w, h) = (width as f32 * scale, height as f32 * scale);
        ctx.draw_image_source(
            Rect::new(
                bounds.x() + (bounds.width() - w) / 2.,
                bounds.y() + (bounds.height() - h) / 2.,
                w,
                h,
            ),
            ImageSource::new(handle),
        );
    }
}

impl Widget for Preview {
    fn measure(&mut self, _: &mut MeasureCtx, constraints: Constraints) -> Size {
        let side = constraints.max.width.min(288.);
        constraints.clamp(Size::new(side, side))
    }

    fn command(&mut self, ctx: &mut EventCtx, command: &Command<'_>) {
        if matches!(self.picture, Picture::Camera(_)) && command.is(FRAME_READY) {
            ctx.request_paint();
        }
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        match &self.picture {
            Picture::Code(gray) => self.draw(ctx, gray.width(), gray.height(), 0, || {
                let rgba: image::RgbaImage = image::buffer::ConvertBuffer::convert(&**gray);
                rgba.into_raw()
            }),
            Picture::Camera(surface) => {
                if let Some(frame) = surface.latest() {
                    self.draw(ctx, frame.width, frame.height, frame.revision, || {
                        frame.rgba.to_vec()
                    });
                }
            }
        }
    }

    fn semantics(&self, ctx: &mut SemanticsCtx) {
        let mut node = SemanticsNode::new(ctx.widget_id(), SemanticsRole::Image, ctx.bounds());
        node.name = Some(
            match self.picture {
                Picture::Code(_) => "Invitation QR code",
                Picture::Camera(_) => "Camera preview",
            }
            .into(),
        );
        ctx.push(node);
    }
}

pub(super) fn generated(shared: &Shared, reader: &ThemeReader, uri: &str) -> widgets::Boxed {
    let code = match encode(uri) {
        Ok(code) => Arc::new(code),
        Err(error) => {
            return widgets::Boxed::new(SettingRow::new("QR code").help(error).build(shared));
        }
    };
    let s = shared.clone();
    let export = code.clone();
    let save = sui::Button::new("Save QR image")
        .theme_when(clone_reader(reader))
        .enabled_from(settings_projection(shared, "save invitation image", |s| {
            !s.cluster.pending
        }))
        .on_press(move || start(&s, Action::Save(export.clone())));
    widgets::Boxed::new(
        Column::new(reader, |_| 8.)
            .with_child(Preview::new(Picture::Code(code)))
            .with_child(save),
    )
}

pub(super) fn scan_controls(shared: &Shared, reader: &ThemeReader) -> impl Widget + use<> {
    let scanning = settings_projection(shared, "scan invitation camera", |s| s.cluster.qr_scanning);
    let s = shared.clone();
    let r = Rc::clone(reader);
    RebuildOnChange::key_from(scanning, move |scanning| {
        if *scanning
            && let Some(surface) = s
                .settings()
                .qr_task
                .as_ref()
                .and_then(|t| t.surface.clone())
        {
            let cancel = s.clone();
            return WidgetPod::new(
                Column::new(&r, |_| 8.)
                    .with_child(Preview::new(Picture::Camera(surface)))
                    .with_child(
                        sui::Button::new("Stop scanning")
                            .theme_when(clone_reader(&r))
                            .on_press(move || cancel.settings_mut().cancel_invitation_qr()),
                    ),
            );
        }
        let idle = settings_projection(&s, "scan invitation idle", |s| !s.cluster.pending);
        let button = |label, action: fn() -> Action| {
            let s = s.clone();
            sui::Button::new(label)
                .theme_when(clone_reader(&r))
                .enabled_from(idle.clone())
                .on_press(move || start(&s, action()))
        };
        WidgetPod::new(
            Flex::horizontal()
                .wrap(FlexWrap::Wrap)
                .gap(8.)
                .with_child(button(
                    "Scan with camera",
                    || Action::Camera(Arc::default()),
                ))
                .with_child(button("Choose QR image", || Action::ChooseImage)),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::AppState;

    const LINK: &str = concat!(
        "sinomo-join://v1/?public_key=example%2Bkey&invite_id=01hxy6qa9k0t9vr4g9n8d3q5c0",
        "&secret=ABCdef4567_ABCDEFGHIJKLMNOpqrstuvwxyz-12345",
        "&channel=lan-tcp,192.0.2.1:3456,example%2Bkey",
        "&channel=lan-quic,%5B2001:db8::1%5D:3456,example%2Bkey",
        "&channel=iroh,iroh:%2F%2Fexample%2Frelay%3Fticket%3D0123456789abcdef,example%2Bkey",
    );

    #[test]
    fn saved_png_opens_the_existing_join_review() {
        let code = encode(LINK).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invitation.png");
        std::fs::write(&path, png_bytes(&code).unwrap()).unwrap();
        let uri = read_image(&path).unwrap();
        assert_eq!(uri, LINK);

        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        shared.set_active_tab(Tab::Settings);
        shared.settings_mut().open_cluster_invitation();
        let (tx, result) = mpsc::channel();
        shared.settings_mut().qr_task = Some(Task {
            result,
            stop: Arc::default(),
            surface: None,
        });
        tx.send(Ok(Outcome::Invitation(uri))).unwrap();
        assert!(pump(&shared));
        let state = shared.settings();
        assert_eq!(state.join_invite, LINK);
        assert!(state.join_confirming);
        assert!(!state.domain_pending(SettingsOperationDomain::Cluster));
        let preview = cluster_join_preview(LINK).unwrap();
        assert_eq!(preview.expires_at, "Checked when joining");
        assert!(preview.issuer.contains("example+key"));
    }

    #[test]
    fn displayed_code_decodes_at_phone_width() -> sui::Result<()> {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let widget = generated(&shared, &shared_reader(&shared), LINK);
        let runtime = sui::Application::new()
            .window(sui::WindowBuilder::new().title("Invitation").root(widget))
            .build()?;
        let app = sui_testing::TestApp::from_runtime(runtime)?;
        let window = app.main_window()?;
        window
            .root()
            .dispatch_event(sui::Event::Window(sui::WindowEvent::Resized(Size::new(
                320., 440.,
            ))))?;
        window
            .get_by_role(SemanticsRole::Button)
            .with_name("Save QR image")
            .expect()
            .to_be_visible()?;
        let screen = window.capture_screenshot()?;
        assert_eq!(
            invitation_in_frame(
                &mut quircs::Quirc::default(),
                screen.width(),
                screen.height(),
                screen.pixels()
            )
            .unwrap()
            .as_deref(),
            Some(LINK)
        );
        Ok(())
    }

    #[test]
    fn unreadable_and_unrelated_images_do_not_supply_a_join_link() {
        let mut decoder = quircs::Quirc::default();
        let blank = GrayImage::from_pixel(200, 200, Luma([255]));
        assert_eq!(invitation_in(&mut decoder, &blank).unwrap(), None);
        for payload in ["https://example.org", "sinomo-join://v1/?secret=incomplete"] {
            assert!(invitation_in(&mut decoder, &encode(payload).unwrap()).is_err());
        }
        assert!(encode(&"a".repeat(4000)).is_err());
    }

    #[test]
    fn changing_the_draft_discards_a_late_camera_result() {
        let shared = Shared::new(AppState::ready(Backend::local_fallback()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, result) = mpsc::channel();
        shared.settings_mut().qr_task = Some(Task {
            result,
            stop: stop.clone(),
            surface: Some(Arc::default()),
        });
        tx.send(Ok(Outcome::Invitation(LINK.into()))).unwrap();
        shared.settings_mut().set_join_invite("new draft".into());
        assert!(stop.load(Ordering::Acquire));
        assert!(!pump(&shared));
        assert_eq!(shared.settings().join_invite, "new draft");
        assert!(!shared.settings().join_confirming);
    }
}
