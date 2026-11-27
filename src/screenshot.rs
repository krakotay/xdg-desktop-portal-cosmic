#![allow(dead_code, unused_variables)]

use cosmic::cosmic_config::CosmicConfigEntry;
use cosmic::iced::clipboard::mime::AsMimeTypes;
use cosmic::iced::keyboard::Key;
use cosmic::iced::keyboard::key::Named;
use cosmic::iced::platform_specific::shell::commands::layer_surface::destroy_layer_surface;
use cosmic::iced::runtime::clipboard;
use cosmic::iced::runtime::platform_specific::wayland::layer_surface::{
    IcedOutput, SctkLayerSurfaceSettings,
};
use cosmic::iced::{Length, Limits, Point, window};
use cosmic::widget::{image as widget_image, space};
use cosmic_client_toolkit::sctk::shell::wlr_layer::{Anchor, KeyboardInteractivity, Layer};
use cosmic_client_toolkit::toplevel_info::ToplevelInfo;
use cosmic_protocols::toplevel_info::v1::client::zcosmic_toplevel_handle_v1::State;
use futures::stream::{self, StreamExt};
use image::RgbaImage;
use rustix::fd::AsFd;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use tokio::sync::mpsc::Sender;

use wayland_client::protocol::wl_output::{Transform, WlOutput};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::ExtForeignToplevelHandleV1;

use crate::app::{CosmicPortal, OutputState};
use crate::config::screenshot::ImageSaveLocation;
use crate::config::{self};
use crate::wayland::{CaptureSource, ShmImage, WaylandHelper};
use crate::widget::keyboard_wrapper::KeyboardWrapper;
use crate::widget::rectangle_selection::DragState;
use crate::{PortalResponse, fl, subscription};

const PREVIEW_EDGE: u32 = 512;
const PREVIEW_CONCURRENCY: usize = 2;

#[derive(Clone, Debug)]
pub struct ScreenshotImage {
    pub rgba: RgbaImage,
    pub handle: cosmic::widget::image::Handle,
}

impl ScreenshotImage {
    fn new<T: AsFd>(img: ShmImage<T>) -> anyhow::Result<Self> {
        let rgba = img.image_transformed()?;
        let handle = cosmic::widget::image::Handle::from_rgba(
            rgba.width(),
            rgba.height(),
            rgba.clone().into_vec(),
        );
        Ok(Self { rgba, handle })
    }

    pub fn width(&self) -> u32 {
        self.rgba.width()
    }

    pub fn height(&self) -> u32 {
        self.rgba.height()
    }
}

#[derive(zbus::DeserializeDict, zbus::Type, Clone, Debug)]
#[zbus(signature = "a{sv}")]
pub struct ScreenshotOptions {
    modal: Option<bool>,
    interactive: Option<bool>,
    /// Custom value allowing the client to request the screenshot destination to be chosen.
    ///
    /// Defaults to false
    choose_destination: Option<bool>,
}

#[derive(zbus::SerializeDict, zbus::Type)]
#[zbus(signature = "a{sv}")]
pub struct ScreenshotResult {
    uri: String,
}

struct ScreenshotBytes {
    bytes: Vec<u8>,
}

impl ScreenshotBytes {
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}

impl AsMimeTypes for ScreenshotBytes {
    fn available(&self) -> std::borrow::Cow<'static, [String]> {
        Cow::Owned(vec!["image/png".to_string()])
    }

    fn as_bytes(&self, mime_type: &str) -> Option<std::borrow::Cow<'static, [u8]>> {
        Some(Cow::Owned(self.bytes.clone()))
    }
}

#[derive(zbus::SerializeDict, zbus::Type)]
#[zbus(signature = "a{sv}")]
struct PickColorResult {
    color: (f64, f64, f64), // (ddd)
}

/// Logical Size and Position of a rectangle
#[derive(Clone, Copy, Debug, Default)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Rect {
    fn intersect(&self, other: Rect) -> Option<Rect> {
        let left = self.left.max(other.left);
        let top = self.top.max(other.top);
        let right = self.right.min(other.right);
        let bottom = self.bottom.min(other.bottom);
        if left < right && top < bottom {
            Some(Rect {
                left,
                top,
                right,
                bottom,
            })
        } else {
            None
        }
    }

    fn translate(&self, x: i32, y: i32) -> Rect {
        Rect {
            left: self.left + x,
            top: self.top + y,
            right: self.right + x,
            bottom: self.bottom + y,
        }
    }

    fn width(&self) -> i32 {
        self.right - self.left
    }

    fn height(&self) -> i32 {
        self.bottom - self.top
    }

    pub fn dimensions(self) -> Option<RectDimension> {
        let width = NonZeroU32::new((self.width()).unsigned_abs())?;
        let height = NonZeroU32::new((self.height()).unsigned_abs())?;
        Some(RectDimension { width, height })
    }
}

#[derive(Clone, Copy)]
pub struct RectDimension {
    width: NonZeroU32,
    height: NonZeroU32,
}

pub struct Screenshot {
    wayland_helper: WaylandHelper,
    tx: Sender<subscription::Event>,
}

impl Screenshot {
    pub fn new(wayland_helper: WaylandHelper, tx: Sender<subscription::Event>) -> Self {
        Self { wayland_helper, tx }
    }

    async fn interactive_output_images(
        &self,
        outputs: &[Output],
    ) -> HashMap<String, ScreenshotImage> {
        let requests: Vec<_> = outputs
            .iter()
            .map(|output| (output.output.clone(), output.name.clone()))
            .collect();
        stream::iter(requests)
            .map(|(output, name)| async move {
                let frame = self
                    .wayland_helper
                    .capture_screenshot_shm(CaptureSource::Output(output))
                    .await
                    .ok_or_else(|| anyhow::anyhow!("screencopy failed for {name}"))?;
                let image =
                    tokio::task::spawn_blocking(move || ScreenshotImage::new(frame)).await??;
                Ok((name, image))
            })
            .buffer_unordered(4)
            .filter_map(|result: anyhow::Result<_>| async {
                result
                    .inspect_err(|err| tracing::warn!("Failed to capture display: {err}"))
                    .ok()
            })
            .collect()
            .await
    }

    pub fn save_rgba(img: &RgbaImage, path: Option<&Path>) -> anyhow::Result<Vec<u8>> {
        // Write to the buffer first since the image data will always be copied to the clipboard.
        // This skips encoding the PNG twice.
        let mut buffer = Vec::new();
        write_png(&mut buffer, img)?;

        if let Some(path) = path {
            std::fs::write(path, &buffer)?;
        }

        Ok(buffer)
    }

    pub fn get_img_path(location: ImageSaveLocation) -> Option<PathBuf> {
        let mut path = match location {
            ImageSaveLocation::Pictures => {
                // First check for XDG_SCREENSHOTS_DIR environment variable
                std::env::var_os("XDG_SCREENSHOTS_DIR")
                    .map(PathBuf::from)
                    .filter(|p| p.is_absolute())
                    .or_else(|| {
                        // Fall back to XDG_PICTURES_DIR/Screenshots or ~/Pictures/Screenshots
                        dirs::picture_dir()
                            .or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
                            .map(|p| p.join("Screenshots"))
                    })
            }
            ImageSaveLocation::Documents => {
                dirs::document_dir().or_else(|| dirs::home_dir().map(|h| h.join("Documents")))
            }
            ImageSaveLocation::Clipboard => None,
        }?;

        // Ensure the directory exists
        if let Err(err) = std::fs::create_dir_all(&path) {
            tracing::error!("Failed to create screenshot directory {:?}: {}", path, err);
            return None;
        }

        let name = jiff::ZonedDateTime::now()
            .strftime("Screenshot_%Y-%m-%d_%H-%M-%S.png")
            .to_string();
        path.push(name);

        Some(path)
    }

    async fn screenshot_inner(&self, outputs: &[Output], app_id: &str) -> anyhow::Result<PathBuf> {
        let wayland_helper = self.wayland_helper.clone();

        let mut bounds_opt: Option<Rect> = None;
        let mut frames = Vec::with_capacity(outputs.len());
        for Output {
            output,
            logical_position: (output_x, output_y),
            logical_size: (output_w, output_h),
            ..
        } in outputs
        {
            let frame = wayland_helper
                .capture_source_shm(CaptureSource::Output(output.clone()), false)
                .await
                .ok_or_else(|| anyhow::anyhow!("shm screencopy failed"))?;
            let frame_image = frame.image_transformed()?;
            let rect = Rect {
                left: *output_x,
                top: *output_y,
                right: output_x.saturating_add(*output_w),
                bottom: output_y.saturating_add(*output_h),
            };
            bounds_opt = Some(match bounds_opt.take() {
                Some(bounds) => Rect {
                    left: bounds.left.min(rect.left),
                    top: bounds.top.min(rect.top),
                    right: bounds.right.max(rect.right),
                    bottom: bounds.bottom.max(rect.bottom),
                },
                None => rect,
            });
            frames.push((frame_image, rect));
        }

        let (file, path) = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let image = combined_image(bounds_opt.unwrap_or_default(), frames);

            let mut file = tempfile::Builder::new()
                .prefix("screenshot-")
                .suffix(".png")
                .tempfile()?;
            {
                write_png(&mut file, &image)?;
            }
            Ok(file.keep()?)
        })
        .await??;

        Ok(path)
    }
}

fn combined_image(bounds: Rect, frames: Vec<(RgbaImage, Rect)>) -> RgbaImage {
    // If we have only one image, crop without scaling
    if frames.len() == 1 {
        let (frame_image, rect) = &frames[0];

        // TODO Don't have explicit scale factor; how to ensure pixel perfect scaling?
        let width_scale = frame_image.width() as f64 / rect.width() as f64;
        let height_scale = frame_image.height() as f64 / rect.height() as f64;

        let width = (bounds.width() as f64 * width_scale).max(0.) as u32;
        let height = (bounds.height() as f64 * height_scale).max(0.) as u32;
        let x = ((bounds.left - rect.left) as f64 * width_scale).max(0.) as u32;
        let y = ((bounds.top - rect.top) as f64 * height_scale).max(0.) as u32;

        return image::imageops::crop_imm(frame_image, x, y, width, height).to_image();
    }

    let width = bounds
        .right
        .saturating_sub(bounds.left)
        .try_into()
        .unwrap_or_default();
    let height = bounds
        .bottom
        .saturating_sub(bounds.top)
        .try_into()
        .unwrap_or_default();
    let mut image = image::RgbaImage::new(width, height);
    for (mut frame_image, rect) in frames {
        let width = rect.width() as u32;
        let height = rect.height() as u32;
        if frame_image.dimensions() != (width, height) {
            frame_image = image::imageops::resize(
                &frame_image,
                width,
                height,
                image::imageops::FilterType::Lanczos3,
            );
        };
        let x = i64::from(rect.left) - i64::from(bounds.left);
        let y = i64::from(rect.top) - i64::from(bounds.top);
        image::imageops::overlay(&mut image, &frame_image, x, y);
    }
    image
}

fn write_png<W: io::Write>(w: W, image: &RgbaImage) -> Result<(), png::EncodingError> {
    let mut encoder = png::Encoder::new(w, image.width(), image.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    writer.write_image_data(image.as_raw())
}

#[derive(Debug, Clone)]
pub enum Msg {
    Capture,
    CaptureWithLocation(ImageSaveLocation),
    Cancel,
    Choice(Choice),
    OutputChanged(WlOutput),
    WindowChosen(ExtForeignToplevelHandleV1),
    PointerAnchor(window::Id, Point),
    WindowPreview(window::Id, ExtForeignToplevelHandleV1, widget_image::Handle),
    Location(usize),
}

#[derive(Debug, Clone)]
pub enum Choice {
    Output(String),
    Rectangle(Rect, DragState),
    Window,
}

impl From<&Choice> for config::screenshot::Choice {
    // Using a reference here to avoid requiring a temporary `Choice` that's only consumed
    fn from(value: &Choice) -> Self {
        match value {
            Choice::Window => config::screenshot::Choice::Window,
            Choice::Rectangle(..) => config::screenshot::Choice::Rectangle,
            Choice::Output(output) => config::screenshot::Choice::Output(Some(output.clone())),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub enum Action {
    #[default]
    ReturnPath,
    SaveToClipboard,
    SaveToPictures,
    SaveToDocuments,
    ChooseFolder, // TODO use document portal to choose folder
    Choice(Choice),
}

#[derive(Clone, Debug)]
pub struct Args {
    pub handle: zbus::ObjectPath<'static>,
    pub app_id: String,
    pub parent_window: String,
    pub options: ScreenshotOptions,
    pub output_images: HashMap<String, ScreenshotImage>,
    toplevels: HashMap<String, Vec<ToplevelInfo>>,
    previews: HashMap<ExtForeignToplevelHandleV1, widget_image::Handle>,
    pointer_anchor: Option<(String, Point)>,
    pub tx: Sender<PortalResponse<ScreenshotResult>>,
    pub choice: Choice,
    pub location: ImageSaveLocation,
    pub action: Action,
}

impl Args {
    fn active_window(&self) -> Option<&ExtForeignToplevelHandleV1> {
        self.toplevels
            .values()
            .flatten()
            .find(|window| window.state.contains(&State::Activated))
            .map(|window| &window.foreign_toplevel)
    }
}

struct Output {
    output: WlOutput,
    logical_position: (i32, i32),
    logical_size: (i32, i32),
    mode_size: Option<(i32, i32)>,
    transform: Transform,
    name: String,
}

fn logical_cursor_position(
    (x, y): (i32, i32),
    (width, height): (i32, i32),
    (logical_width, logical_height): (i32, i32),
    transform: Transform,
) -> Option<Point> {
    if width <= 0 || height <= 0 || logical_width <= 0 || logical_height <= 0 {
        return None;
    }
    // COSMIC transforms the output-local coordinates into the capture buffer's
    // coordinates around the native mode size. Undo that transform before scaling.
    let (x, y) = match transform {
        Transform::Normal => (x, y),
        Transform::_90 => (y, height.saturating_sub(x)),
        Transform::_180 => (width.saturating_sub(x), height.saturating_sub(y)),
        Transform::_270 => (width.saturating_sub(y), x),
        Transform::Flipped => (width.saturating_sub(x), y),
        Transform::Flipped90 => (y, x),
        Transform::Flipped180 => (x, height.saturating_sub(y)),
        Transform::Flipped270 => (width.saturating_sub(y), height.saturating_sub(x)),
        _ => return None,
    };
    let (width, height) = if matches!(
        transform,
        Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270
    ) {
        (height, width)
    } else {
        (width, height)
    };
    // The compositor can round the final physical coordinate up at a scaled edge.
    let x = x.clamp(0, width) as f32 * logical_width as f32 / width as f32;
    let y = y.clamp(0, height) as f32 * logical_height as f32 / height as f32;
    Some(Point::new(x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_position_uses_logical_coordinates_on_scaled_displays() {
        assert_eq!(
            logical_cursor_position((1200, 600), (2400, 1200), (1600, 800), Transform::Normal),
            Some(Point::new(800.0, 400.0)),
        );
    }

    #[test]
    fn cursor_position_undoes_native_output_rotation() {
        assert_eq!(
            logical_cursor_position((150, 1125), (2400, 1200), (800, 1600), Transform::_90),
            Some(Point::new(750.0, 700.0)),
        );
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Screenshot")]
impl Screenshot {
    async fn screenshot(
        &self,
        #[zbus(connection)] connection: &zbus::Connection,
        handle: zbus::ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        options: ScreenshotOptions,
    ) -> PortalResponse<ScreenshotResult> {
        // connection.object_server().at(&handle, Request);

        // The screenshot handler is created when the portal is launched, but requests are
        // handled on demand. The handler does not store extra state such as a reference to the
        // portal. Storing a copy of the config is unideal because it would remain out of date.
        //
        // The most straightforward solution is to load the screenshot config here
        let config = config::Config::load().0.screenshot;

        // TODO create handle, show dialog
        let mut outputs = Vec::new();
        for output in self.wayland_helper.outputs() {
            let Some(info) = self.wayland_helper.output_info(&output) else {
                tracing::warn!("Output {:?} has no info", output);
                continue;
            };
            let Some(name) = info.name.clone() else {
                tracing::warn!("Output {:?} has no name", output);
                continue;
            };
            let Some(logical_position) = info.logical_position else {
                tracing::warn!("Output {:?} has no position", output);
                continue;
            };
            let Some(logical_size) = info.logical_size else {
                tracing::warn!("Output {:?} has no size", output);
                continue;
            };
            outputs.push(Output {
                output,
                logical_position,
                logical_size,
                mode_size: info
                    .modes
                    .iter()
                    .find(|mode| mode.current)
                    .map(|mode| mode.dimensions),
                transform: info.transform,
                name,
            });
        }
        if outputs.is_empty() {
            tracing::error!("No output");
            return PortalResponse::Other;
        };

        // if interactive, send image to be used by screenshot editor & await response via channel
        if options.interactive.unwrap_or_default() {
            let started = std::time::Instant::now();
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            let first_output = &*outputs[0].name;
            // Request metadata before the display frames so the cursor can be resolved
            // on the same Wayland queue before the picker opens, even if it never moves.
            let cursors: Vec<_> = outputs
                .iter()
                .filter_map(|output| {
                    self.wayland_helper
                        .cursor_session(CaptureSource::Output(output.output.clone()))
                        .map(|session| (output, session))
                })
                .collect();
            let toplevels = outputs
                .iter()
                .map(|output| {
                    (
                        output.name.clone(),
                        self.wayland_helper.output_toplevels(&output.output),
                    )
                })
                .collect();
            let output_images = self.interactive_output_images(&outputs).await;
            let pointer_anchor = cursors.into_iter().find_map(|(output, cursor)| {
                let point = logical_cursor_position(
                    cursor.cursor_position()?,
                    output.mode_size?,
                    output.logical_size,
                    output.transform,
                )?;
                Some((output.name.clone(), point))
            });
            tracing::debug!(elapsed = ?started.elapsed(), anchored = pointer_anchor.is_some(), "Prepared interactive screenshot");
            if output_images.len() != outputs.len()
                && !matches!(config.choice, config::screenshot::Choice::Window)
            {
                return PortalResponse::Other;
            }
            // TODO: Maybe replace config's Choice with Choice from this file
            let choice = match config.choice {
                config::screenshot::Choice::Output(Some(output))
                    if outputs.iter().any(|Output { name, .. }| output == *name) =>
                {
                    Choice::Output(output)
                }
                config::screenshot::Choice::Output(_) => Choice::Output(first_output.into()),
                config::screenshot::Choice::Rectangle => {
                    // Use saved rectangle from config if available
                    let rect = config
                        .last_rectangle
                        .map(|r| Rect {
                            left: r.left,
                            top: r.top,
                            right: r.right,
                            bottom: r.bottom,
                        })
                        .unwrap_or_default();
                    Choice::Rectangle(rect, DragState::default())
                }
                config::screenshot::Choice::Window => Choice::Window,
            };
            if let Err(err) = self
                .tx
                .send(subscription::Event::Screenshot(Args {
                    handle: handle.to_owned(),
                    app_id: app_id.to_string(),
                    parent_window: parent_window.to_string(),
                    action: if options.choose_destination.unwrap_or_default() {
                        Action::SaveToClipboard
                    } else {
                        Action::ReturnPath
                    },
                    options,
                    output_images,
                    toplevels,
                    previews: HashMap::new(),
                    pointer_anchor,
                    tx,
                    location: config.save_location,
                    // TODO cover all outputs at start of rectangle?
                    choice,
                    // will be updated
                }))
                .await
            {
                tracing::error!("Failed to send screenshot event, {}", err);
                return PortalResponse::Other;
            }
            if let Some(res) = rx.recv().await {
                return res;
            } else {
                return PortalResponse::Cancelled::<ScreenshotResult>;
            }
        }

        let doc_path = match self.screenshot_inner(&outputs, app_id).await {
            Ok(res) => res,
            Err(err) => {
                tracing::error!("Failed to capture screenshot: {}", err);
                return PortalResponse::Other;
            }
        };

        // connection.object_server().remove::<Request, _>(&handle);
        PortalResponse::Success(ScreenshotResult {
            uri: format!("file:///{}", doc_path.display()),
        })
    }

    async fn pick_color(
        &self,
        handle: zbus::ObjectPath<'_>,
        app_id: &str,
        parent_window: &str,
        option: HashMap<String, zbus::Variant<'_>>,
    ) -> PortalResponse<PickColorResult> {
        // TODO create handle
        // XXX implement
        PortalResponse::Other
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        2
    }
}

pub(crate) fn view(portal: &CosmicPortal, id: window::Id) -> cosmic::Element<'_, Msg> {
    let Some((i, output)) = portal.outputs.iter().enumerate().find(|(i, o)| o.id == id) else {
        return space::horizontal().width(Length::Fixed(1.0)).into();
    };
    let Some(args) = portal.screenshot_args.as_ref() else {
        return space::horizontal().width(Length::Fixed(1.0)).into();
    };

    let img = args.output_images.get(&output.name);
    let can_capture_desktop = portal
        .outputs
        .iter()
        .all(|output| args.output_images.contains_key(&output.name));
    let theme = portal.core.system_theme().cosmic();
    KeyboardWrapper::new(
        crate::widget::screenshot::ScreenshotSelection::new(
            args.choice.clone(),
            img,
            can_capture_desktop,
            (!matches!(args.choice, Choice::Window) || args.active_window().is_some())
                .then_some(Msg::Capture),
            Msg::Cancel,
            output,
            id,
            Msg::OutputChanged,
            Msg::Choice,
            args.toplevels
                .get(&output.name)
                .map(Vec::as_slice)
                .unwrap_or_default(),
            &args.previews,
            Msg::WindowChosen,
            Msg::PointerAnchor,
            &portal.location_options,
            args.location as usize,
            Msg::Location,
            theme.spacing,
            i as u128,
        ),
        |key, modifiers| {
            if modifiers.control() {
                match key {
                    Key::Named(Named::Copy) => {
                        return Some(Msg::CaptureWithLocation(ImageSaveLocation::Clipboard));
                    }
                    Key::Named(Named::Save) => {
                        return Some(Msg::CaptureWithLocation(ImageSaveLocation::Pictures));
                    }
                    Key::Character(ref value) => {
                        let value = value.as_str();
                        if value.eq_ignore_ascii_case("c") {
                            return Some(Msg::CaptureWithLocation(ImageSaveLocation::Clipboard));
                        } else if value.eq_ignore_ascii_case("s") {
                            return Some(Msg::CaptureWithLocation(ImageSaveLocation::Pictures));
                        }
                    }
                    _ => {}
                }
            }

            match key {
                Key::Named(Named::Enter) => Some(Msg::Capture),
                Key::Named(Named::Escape) => Some(Msg::Cancel),
                _ => None,
            }
        },
    )
    .into()
}

pub fn update_msg(
    portal: &mut CosmicPortal,
    msg: Msg,
) -> cosmic::Task<cosmic::Action<crate::app::Msg>> {
    match msg {
        Msg::Capture => {
            if let Some(args) = portal.screenshot_args.as_ref()
                && matches!(args.choice, Choice::Window)
            {
                return match args.active_window().cloned() {
                    Some(window) => update_msg(portal, Msg::WindowChosen(window)),
                    None => cosmic::Task::none(),
                };
            }
            let mut cmds: Vec<cosmic::Task<cosmic::Action<crate::app::Msg>>> = portal
                .outputs
                .iter()
                .map(|o| destroy_layer_surface(o.id))
                .collect();
            let Some(args) = portal.screenshot_args.take() else {
                tracing::error!("Failed to find screenshot Args for Capture message.");
                return cosmic::Task::batch(cmds);
            };
            let outputs = portal.outputs.clone();
            let Args {
                tx,
                choice,
                output_images: mut images,
                location,
                ..
            } = args;

            let mut success = true;
            let image_path = Screenshot::get_img_path(location);

            match choice {
                Choice::Output(name) => {
                    if let Some(img) = images.remove(&name) {
                        if let Ok(buffer) = Screenshot::save_rgba(&img.rgba, image_path.as_deref())
                            .inspect_err(|err| {
                                tracing::error!("Failed to capture screenshot: {:?}", err);
                                success = false;
                            })
                        {
                            cmds.push(clipboard::write_data(ScreenshotBytes::new(buffer)));
                        }
                    } else {
                        tracing::error!("Failed to find output {}", name);
                        success = false;
                    }
                }
                Choice::Rectangle(r, s) => {
                    if let Some(RectDimension { width, height }) = r.dimensions() {
                        // Construct Rgba image with size of rect
                        // then overlay the part of each image that intersects with the rect
                        //let mut img = RgbaImage::new(width.get(), height.get());

                        let frames = images
                            .into_iter()
                            .filter_map(|(name, raw_img)| {
                                let output = outputs.iter().find(|o| o.name == name)?;
                                let pos = output.logical_pos;
                                let output_rect = Rect {
                                    left: pos.0,
                                    top: pos.1,
                                    right: pos.0 + output.logical_size.0 as i32,
                                    bottom: pos.1 + output.logical_size.1 as i32,
                                };

                                let intersect = r.intersect(output_rect)?;

                                Some((raw_img.rgba, output_rect))
                            })
                            .collect::<Vec<_>>();
                        let img = combined_image(r, frames);

                        if let Ok(buffer) = Screenshot::save_rgba(&img, image_path.as_deref())
                            .inspect_err(|err| {
                                tracing::error!("Failed to capture screenshot: {:?}", err);
                                success = false;
                            })
                        {
                            cmds.push(clipboard::write_data(ScreenshotBytes::new(buffer)));
                        }
                    } else {
                        success = false;
                    }
                }
                Choice::Window => unreachable!("Window capture is handled before taking the args"),
            }

            let response = capture_response(success, image_path.as_deref());

            tokio::spawn(async move {
                if let Err(err) = tx.send(response).await {
                    tracing::error!("Failed to send screenshot event");
                }
            });
            cosmic::Task::batch(cmds)
        }
        Msg::CaptureWithLocation(location) => {
            if let Some(args) = portal.screenshot_args.as_mut() {
                args.location = location;
            } else {
                tracing::error!("Failed to find screenshot Args for CaptureWithLocation message.");
                return cosmic::Task::none();
            }
            update_msg(portal, Msg::Capture)
        }
        Msg::Cancel => {
            portal.screenshot_previews = None;
            let cmds = portal.outputs.iter().map(|o| destroy_layer_surface(o.id));
            let Some(args) = portal.screenshot_args.take() else {
                tracing::error!("Failed to find screenshot Args for Cancel message.");
                return cosmic::Task::batch(cmds);
            };
            let Args { tx, .. } = args;
            tokio::spawn(async move {
                if let Err(err) = tx.send(PortalResponse::Cancelled).await {
                    tracing::error!("Failed to send screenshot event");
                }
            });

            cosmic::Task::batch(cmds)
        }
        Msg::Choice(c) => {
            let choice = (&c).into();
            // Only save config when drag is finished to avoid disk writes on every mouse motion
            let should_save_config =
                !matches!(&c, Choice::Rectangle(_, s) if *s != DragState::None);
            let last_rect = if let Choice::Rectangle(r, _) = &c {
                portal.prev_rectangle = Some(*r);
                Some(config::screenshot::Rect {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                })
            } else {
                portal.config.screenshot.last_rectangle
            };

            let mut previews = cosmic::Task::none();
            if let Some(args) = portal.screenshot_args.as_mut() {
                let was_window = matches!(args.choice, Choice::Window);
                args.choice = c;
                if matches!(args.choice, Choice::Window) && !was_window {
                    previews = start_window_previews(portal);
                } else if !matches!(args.choice, Choice::Window) {
                    portal.screenshot_previews = None;
                }
            } else {
                tracing::error!("Failed to find screenshot Args for Choice message.");
            }
            if should_save_config {
                let save = cosmic::task::message(crate::app::Msg::ConfigSetScreenshot(
                    config::screenshot::Screenshot {
                        choice,
                        last_rectangle: last_rect,
                        ..portal.config.screenshot
                    },
                ));
                return cosmic::Task::batch([previews, save]);
            }
            previews
        }
        Msg::OutputChanged(wl_output) => {
            if let (Some(args), Some(o)) = (
                portal.screenshot_args.as_mut(),
                portal
                    .outputs
                    .iter()
                    .find(|o| o.output == wl_output)
                    .map(|o| o.name.clone()),
            ) {
                args.choice = Choice::Output(o);
            } else {
                tracing::error!(
                    "Failed to find output for OutputChange message: {:?}",
                    wl_output
                );
            }
            portal.active_output = Some(wl_output);
            cosmic::Task::none()
        }
        Msg::WindowChosen(window) => capture_window(portal, window),
        Msg::PointerAnchor(id, point) => {
            if portal.screenshot_args.is_some()
                && let Some(output) = portal.outputs.iter_mut().find(|output| output.id == id)
            {
                output.screenshot_anchor.get_or_insert(point);
            }
            cosmic::Task::none()
        }
        Msg::WindowPreview(generation, window, preview) => {
            if portal
                .screenshot_previews
                .as_ref()
                .is_some_and(|(id, _)| *id == generation)
                && let Some(args) = portal.screenshot_args.as_mut()
            {
                args.previews.insert(window, preview);
            }
            cosmic::Task::none()
        }
        Msg::Location(loc) => {
            if let Some(args) = portal.screenshot_args.as_mut() {
                let loc = match loc {
                    loc if loc == ImageSaveLocation::Clipboard as usize => {
                        ImageSaveLocation::Clipboard
                    }
                    loc if loc == ImageSaveLocation::Pictures as usize => {
                        ImageSaveLocation::Pictures
                    }
                    loc if loc == ImageSaveLocation::Documents as usize => {
                        ImageSaveLocation::Documents
                    }
                    _ => args.location,
                };
                args.location = loc;
                cosmic::task::message(crate::app::Msg::ConfigSetScreenshot(
                    config::screenshot::Screenshot {
                        save_location: loc,
                        choice: (&mut portal.config.screenshot.choice).into(),
                        last_rectangle: portal.config.screenshot.last_rectangle,
                    },
                ))
            } else {
                tracing::error!("Failed to find screenshot Args for Location message.");
                cosmic::Task::none()
            }
        }
    }
}

fn capture_response(success: bool, path: Option<&Path>) -> PortalResponse<ScreenshotResult> {
    if success {
        PortalResponse::Success(ScreenshotResult {
            uri: path.map_or_else(
                || "clipboard:///".into(),
                |path| format!("file:///{}", path.display()),
            ),
        })
    } else {
        PortalResponse::Other
    }
}

fn capture_window(
    portal: &mut CosmicPortal,
    window: ExtForeignToplevelHandleV1,
) -> cosmic::app::Task<crate::app::Msg> {
    let Some(helper) = portal.wayland_helper.clone() else {
        return cosmic::Task::none();
    };
    if !portal
        .screenshot_args
        .as_ref()
        .is_some_and(|args| matches!(args.choice, Choice::Window))
    {
        return cosmic::Task::none();
    }

    portal.screenshot_previews = None;
    let Args { tx, location, .. } = portal.screenshot_args.take().unwrap();
    let capture = cosmic::Task::future(async move {
        let path = Screenshot::get_img_path(location);
        let frame = helper
            .capture_screenshot_shm(CaptureSource::Toplevel(window))
            .await;
        let result = tokio::task::spawn_blocking(move || {
            let buffer = (|| {
                let image = frame.ok_or_else(|| anyhow::anyhow!("window screencopy failed"))?;
                Screenshot::save_rgba(&image.image_transformed()?, path.as_deref())
            })()
            .inspect_err(|err| tracing::error!("Failed to capture window: {err}"));
            (
                capture_response(buffer.is_ok(), path.as_deref()),
                buffer.ok(),
            )
        })
        .await
        .unwrap_or((PortalResponse::Other, None));
        let _ = tx.send(result.0).await;
        result.1
    })
    .then(|buffer| match buffer {
        Some(buffer) => clipboard::write_data(ScreenshotBytes::new(buffer)),
        None => cosmic::Task::none(),
    });

    cosmic::Task::batch(
        portal
            .outputs
            .iter()
            .map(|output| destroy_layer_surface(output.id))
            .chain([capture]),
    )
}

fn start_window_previews(portal: &mut CosmicPortal) -> cosmic::app::Task<crate::app::Msg> {
    let (Some(args), Some(helper)) = (&portal.screenshot_args, &portal.wayland_helper) else {
        return cosmic::Task::none();
    };
    let generation = window::Id::unique();
    let mut seen = HashSet::new();
    let mut windows: Vec<_> = args
        .toplevels
        .values()
        .flatten()
        .filter(|info| {
            !args.previews.contains_key(&info.foreign_toplevel)
                && seen.insert(info.foreign_toplevel.clone())
        })
        .collect();
    windows.sort_by_key(|info| !info.state.contains(&State::Activated));
    let windows = windows
        .into_iter()
        .map(|info| info.foreign_toplevel.clone())
        .collect::<Vec<_>>();
    let helper = helper.clone();
    let previews = stream::iter(windows.into_iter().map(move |window| {
        let helper = helper.clone();
        async move {
            let frame = helper
                .capture_screenshot_shm(CaptureSource::Toplevel(window.clone()))
                .await?;
            let preview = tokio::task::spawn_blocking(move || frame.thumbnail(PREVIEW_EDGE))
                .await
                .ok()?
                .ok()?;
            let handle = widget_image::Handle::from_rgba(
                preview.width(),
                preview.height(),
                preview.into_raw(),
            );
            Some(crate::app::Msg::Screenshot(Msg::WindowPreview(
                generation, window, handle,
            )))
        }
    }))
    .buffer_unordered(PREVIEW_CONCURRENCY)
    .filter_map(std::future::ready);
    let (task, handle) = cosmic::task::stream(previews).abortable();
    portal.screenshot_previews = Some((generation, handle.abort_on_drop()));
    task
}

pub fn update_args(
    portal: &mut CosmicPortal,
    args: Args,
) -> cosmic::Task<cosmic::Action<crate::app::Msg>> {
    if portal.outputs.is_empty() {
        tracing::warn!("No outputs available to show the screenshot picker");
        return cosmic::Task::none();
    }

    // update output bg sources
    if let Ok(c) = cosmic::cosmic_config::Config::new_state(
        cosmic_bg_config::NAME,
        cosmic_bg_config::state::State::version(),
    ) {
        let bg_state = match cosmic_bg_config::state::State::get_entry(&c) {
            Ok(state) => state,
            Err((err, s)) => {
                tracing::error!("Failed to get bg config state: {:?}", err);
                s
            }
        };
        for o in &mut portal.outputs {
            let source = bg_state.wallpapers.iter().find(|s| s.0 == o.name);
            o.bg_source = Some(source.cloned().map(|s| s.1).unwrap_or_else(|| {
                cosmic_bg_config::Source::Path(
                    "/usr/share/backgrounds/cosmic/orion_nebula_nasa_heic0601a.jpg".into(),
                )
            }));
        }
    } else {
        tracing::error!("Failed to get bg config state");
        for o in &mut portal.outputs {
            o.bg_source = Some(cosmic_bg_config::Source::Path(
                "/usr/share/backgrounds/cosmic/orion_nebula_nasa_heic0601a.jpg".into(),
            ));
        }
    }
    portal.location_options = vec![
        fl!("save-to", "clipboard"),
        fl!("save-to", "pictures"),
        fl!("save-to", "documents"),
    ];

    portal.screenshot_previews = None;
    for output in &mut portal.outputs {
        output.screenshot_anchor = args
            .pointer_anchor
            .as_ref()
            .filter(|(name, _)| *name == output.name)
            .map(|(_, point)| *point);
    }
    let show_previews = matches!(args.choice, Choice::Window);
    let mut cmds = Vec::new();
    if portal.screenshot_args.replace(args).is_none() {
        // iterate over outputs and create a layer surface for each
        cmds.extend(portal.outputs.iter().map(
            |OutputState {
                 output, id, name, ..
             }| {
                let id = *id;
                let output = output.clone();
                let name = name.clone();
                cosmic::surface::surface_task::<crate::app::Msg>(
                    cosmic::surface::action::simple_layer_shell::<crate::app::Msg>(
                        Default::default,
                        move || SctkLayerSurfaceSettings {
                            id,
                            layer: Layer::Overlay,
                            keyboard_interactivity: KeyboardInteractivity::Exclusive,
                            input_zone: None,
                            anchor: Anchor::all(),
                            output: IcedOutput::Output(output.clone()),
                            namespace: "screenshot".to_string(),
                            size: Some((None, None)),
                            exclusive_zone: -1,
                            size_limits: Limits::NONE.min_height(1.0).min_width(1.0),
                            ..Default::default()
                        },
                        None::<fn() -> cosmic::Element<'static, cosmic::Action<crate::app::Msg>>>,
                    ),
                )
            },
        ));
    } else {
        tracing::info!("Existing screenshot args updated");
    }
    if show_previews {
        cmds.push(start_window_previews(portal));
    }
    cosmic::Task::batch(cmds)
}
