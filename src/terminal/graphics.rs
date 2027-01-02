//! Kitty graphics protocol handling: uploads, placement, animation, deletion and replies.
//!
//! Large images are decoded in the background. They are stored and placed at once, so that the
//! text after them is laid out correctly, and their pixels follow later. Whatever depends on an
//! unfinished image, including replies, waits in `GraphicsState::pending` to keep its order.
//!
//! Only in-band transmission is supported. File and shared-memory transfers are refused, so
//! terminal output can never make Velox read or delete files.

use super::terminal::Terminal;
use crate::graphics::base64::Base64Decoder;
use crate::config::config::GraphicsConfig;
use crate::graphics::command::{Action, GraphicsCommand, supported_features};
use crate::graphics::decode::{EncodedImage, payload_limit};
use crate::graphics::store::{GraphicsStore, ImageRef, PlacementGeometry, placement_at};
use crate::graphics::worker::{self, Task};
use crate::graphics::{GraphicsError, ImageData, MAX_IMAGE_BYTES, checked_pixel_count};
use crate::screen::grid::Grid;
use std::collections::VecDeque;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

/// Commands that may wait for unfinished images before the terminal stops to finish them.
const MAX_PENDING: usize = 256;

const BAD_BASE64: GraphicsError = GraphicsError::invalid("invalid base64 data");
const TOO_MUCH_DATA: GraphicsError = GraphicsError::new("EFBIG", "too much data");
const NOT_FOUND: GraphicsError = GraphicsError::new("ENOENT", "image not found");

/// Graphics state of a terminal, apart from the images stored in its grids.
pub(super) struct GraphicsState {
    enabled: bool,
    /// Maximum bytes of decoded images per screen.
    limit: usize,
    /// Image being received in chunks.
    upload: Option<Box<GraphicsUpload>>,
    /// Work waiting for images to be decoded, in the order it was received.
    pending: VecDeque<Pending>,
    /// Set after each command, for `Terminal::feed_until`.
    pub(super) command_run: bool,
}

impl GraphicsState {
    pub(super) fn new(config: &GraphicsConfig) -> Self {
        Self {
            enabled: config.enabled(),
            limit: config.screen_limit_bytes(),
            upload: None,
            pending: VecDeque::new(),
            command_run: false,
        }
    }
}

type Decoding = Task<Result<ImageData, GraphicsError>>;

/// One step that cannot be completed yet. Images are referred to by their key.
enum Pending {
    Image(u64, GraphicsCommand, Decoding),
    Frame(u64, GraphicsCommand, Decoding),
    /// An animation command, or `d=f`.
    Command(u64, GraphicsCommand),
    Reply(Vec<u8>),
}

impl Pending {
    /// Whether completing this step may send something to the client.
    fn may_reply(&self) -> bool {
        match self {
            Self::Image(_, cmd, _) | Self::Frame(_, cmd, _) | Self::Command(_, cmd) => {
                cmd.quiet_level() < 2 && (cmd.image_id != 0 || cmd.image_number != 0)
            }
            Self::Reply(_) => true,
        }
    }
}

/// An image transmission in progress.
pub(super) struct GraphicsUpload {
    cmd: GraphicsCommand,
    decoder: Base64Decoder,
    data: Vec<u8>,
    limit: usize,
    /// First failure; remaining chunks are swallowed and the error is reported at the end.
    error: Option<GraphicsError>,
}

impl GraphicsUpload {
    fn new(cmd: GraphicsCommand) -> Self {
        let format = cmd.format.unwrap_or_default();
        Self {
            limit: payload_limit(format, cmd.zlib, cmd.data_width, cmd.data_height),
            cmd,
            decoder: Base64Decoder::default(),
            data: Vec::new(),
            error: check_supported(&cmd).err(),
        }
    }

    fn append(&mut self, payload: &[u8]) {
        if self.error.is_some() {
            return;
        }
        if self.decoder.decode_into(payload, &mut self.data).is_err() {
            self.fail(BAD_BASE64);
        } else if self.data.len() > self.limit {
            self.fail(TOO_MUCH_DATA);
        }
    }

    fn fail(&mut self, error: GraphicsError) {
        self.error = Some(error);
        self.data = Vec::new();
    }

    fn finish(mut self) -> Result<EncodedImage, GraphicsError> {
        if self.error.is_none() && self.decoder.finish(&mut self.data).is_err() {
            self.fail(BAD_BASE64);
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        Ok(EncodedImage {
            format: self.cmd.format.unwrap_or_default(),
            zlib: self.cmd.zlib,
            width: self.cmd.data_width,
            height: self.cmd.data_height,
            data: self.data,
        })
    }
}

fn check_supported(cmd: &GraphicsCommand) -> Result<(), GraphicsError> {
    if cmd.image_id != 0 && cmd.image_number != 0 {
        Err(GraphicsError::invalid("both image id and number given"))
    } else if cmd.indirect_medium {
        Err(GraphicsError::invalid("only direct transmission is supported"))
    } else if cmd.unicode_placeholder {
        Err(GraphicsError::invalid("unicode placeholders are not supported"))
    } else if cmd.relative {
        Err(GraphicsError::invalid("relative placements are not supported"))
    } else {
        Ok(())
    }
}

impl Terminal {
    /// Executes one graphics command: the APC string without its leading `G`.
    pub(crate) fn handle_graphics_command(&mut self, command: &[u8]) {
        if !self.graphics.enabled {
            return;
        }
        self.graphics.command_run = true;
        self.run_graphics_command(command);
        if !self.graphics.pending.is_empty() {
            self.poll_graphics();
            if self.graphics.pending.len() > MAX_PENDING {
                self.settle_graphics();
            }
        }
    }

    fn run_graphics_command(&mut self, command: &[u8]) {
        let (control, payload) = match command.iter().position(|&b| b == b';') {
            Some(i) => (&command[..i], &command[i + 1..]),
            None => (command, &[][..]),
        };
        let cmd = match GraphicsCommand::parse(control) {
            Ok(cmd) => cmd,
            Err((cmd, error)) => {
                self.graphics.upload = None;
                self.reply_graphics(&cmd, Err(error));
                return;
            }
        };
        if let Some(features) = supported_features(control) {
            self.reply_features(&cmd, &features);
            return;
        }

        if let Some(mut upload) = self.graphics.upload.take()
            && cmd.continues(&upload.cmd)
        {
            upload.cmd.quiet = cmd.quiet.or(upload.cmd.quiet);
            self.receive_chunk(upload, payload, cmd.more);
            return;
        }

        match cmd.action.unwrap_or_default() {
            Action::Transmit | Action::TransmitAndDisplay | Action::Query | Action::Frame => {
                self.receive_chunk(Box::new(GraphicsUpload::new(cmd)), payload, cmd.more);
            }
            Action::Display => {
                let result = self.display_stored_image(&cmd);
                let cmd = match result {
                    Ok(image_id) => GraphicsCommand { image_id, ..cmd },
                    Err(_) => cmd,
                };
                self.reply_graphics(&cmd, result.map(|_| ()));
            }
            Action::Delete => self.delete_graphics(&cmd),
            Action::Control | Action::Compose => self.run_animation_command(&cmd),
        }
    }

    /// Discards a partially received image.
    pub(crate) fn abort_graphics_upload(&mut self) {
        self.graphics.upload = None;
    }

    fn receive_chunk(&mut self, mut upload: Box<GraphicsUpload>, payload: &[u8], more: bool) {
        upload.append(payload);
        if more {
            self.graphics.upload = Some(upload);
            return;
        }
        let mut cmd = upload.cmd;
        let result = upload.finish().and_then(|image| {
            let size = image.dimensions();
            if let Some((width, height)) = size
                && checked_pixel_count(width, height)? * size_of::<u32>() > self.graphics.limit
            {
                return Err(GraphicsError::new("EFBIG", "image exceeds the memory limit"));
            }
            match cmd.action.unwrap_or_default() {
                // Clients expect the answer to a query before anything they ask for later, and
                // wait for it, so this is never put off.
                Action::Query => image.decode().map(|_| true),
                Action::Frame => self.receive_frame(&cmd, image, size),
                _ => self.receive_image(&mut cmd, image, size),
            }
        });
        match result {
            Ok(false) => {} // Replied to once decoded.
            Ok(true) => self.reply_graphics(&cmd, Ok(())),
            Err(e) => self.reply_graphics(&cmd, Err(e)),
        }
    }

    /// Stores and, for `a=T`, displays an image. Returns false if it is still being decoded.
    fn receive_image(
        &mut self,
        cmd: &mut GraphicsCommand,
        image: EncodedImage,
        size: Option<(u32, u32)>,
    ) -> Result<bool, GraphicsError> {
        let display = cmd.action == Some(Action::TransmitAndDisplay);
        // An image that can be neither shown nor referred to later is not worth keeping.
        if !display && cmd.image_id == 0 && cmd.image_number == 0 {
            return image.decode().map(|_| true);
        }
        let background =
            size.is_some_and(|(w, h)| worker::is_worthwhile(u64::from(w) * u64::from(h)));
        let (size, data) = match size {
            Some(size) if background => (size, None),
            _ => {
                let data = image.decode()?;
                ((data.width, data.height), Some(Arc::new(data)))
            }
        };
        let geometry = display.then(|| self.resolve_geometry(cmd, size)).transpose()?;

        let limit = self.graphics.limit;
        let grid = self.active_grid_mut();
        if cmd.image_number != 0 {
            cmd.image_id = grid.graphics.as_ref().map_or(1 << 31, |g| g.allocate_id());
        }
        let mut result = Ok(0);
        grid.update_graphics(|store| {
            let inserted = store.insert_image(cmd.image_id, cmd.image_number, size, data, limit);
            let (key, damage) = match inserted {
                Ok((key, damage)) => (Ok(key), damage),
                Err(e) => (Err(e), None),
            };
            result = key;
            damage
        });
        let key = result?;
        if let Some(geometry) = geometry {
            self.place_image(cmd, key, geometry);
        }
        if background {
            self.decode_later(image, size, |task| Pending::Image(key, *cmd, task));
        }
        Ok(!background)
    }

    /// Adds or edits an animation frame. Returns false if it is still being decoded.
    fn receive_frame(
        &mut self,
        cmd: &GraphicsCommand,
        image: EncodedImage,
        size: Option<(u32, u32)>,
    ) -> Result<bool, GraphicsError> {
        let key = self.find_image(cmd)?.key;
        let (width, height) = size.unwrap_or_default();
        let large = worker::is_worthwhile(u64::from(width) * u64::from(height));
        if !self.graphics.pending.is_empty() || large {
            self.decode_later(image, (width, height), |task| Pending::Frame(key, *cmd, task));
            return Ok(false);
        }
        let data = image.decode()?;
        self.load_frame(key, cmd, data).map(|()| true)
    }

    fn decode_later(
        &mut self,
        image: EncodedImage,
        (width, height): (u32, u32),
        pending: impl FnOnce(Decoding) -> Pending,
    ) {
        // A frame of unknown size could be as large as allowed.
        let decoded = match width as usize * height as usize * size_of::<u32>() {
            0 => MAX_IMAGE_BYTES,
            bytes => bytes,
        };
        let task = Task::new(decoded + image.data.len(), move || image.decode());
        self.graphics.pending.push_back(pending(task));
        // With too much outstanding, finish earlier images first. That slows the client down.
        while let Some(Pending::Image(.., task) | Pending::Frame(.., task)) =
            self.graphics.pending.back_mut()
            && !task.enqueue()
        {
            self.complete_next(true);
        }
    }

    /// Completes the steps whose images have been decoded. Returns whether there were any.
    pub fn poll_graphics(&mut self) -> bool {
        self.complete_pending(false)
    }

    /// Completes every pending step, decoding images on this thread if necessary.
    pub fn settle_graphics(&mut self) {
        self.complete_pending(true);
    }

    /// Called before replying to another request, as replies must be sent in order.
    pub(super) fn settle_graphics_replies(&mut self) {
        if self.graphics.pending.iter().any(Pending::may_reply) {
            self.settle_graphics();
        }
    }

    fn complete_pending(&mut self, wait: bool) -> bool {
        let mut progress = false;
        while self.complete_next(wait) {
            progress = true;
        }
        progress
    }

    /// Completes the first pending step, if there is one and its image is ready or `wait` is set.
    fn complete_next(&mut self, wait: bool) -> bool {
        let Some(step) = self.graphics.pending.pop_front() else {
            return false;
        };
        {
            // Nobody needs the pixels of an image that was deleted or replaced in the meantime.
            let image_exists = |key| {
                let stored = |grid: &Grid| grid.graphics.as_ref().is_some_and(|g| g.contains(key));
                stored(&self.grid) || stored(&self.alt_grid)
            };
            let decode = |task: Decoding| if wait { Ok(task.wait()) } else { task.try_take().ok_or(task) };
            match step {
                Pending::Image(key, cmd, _) if !image_exists(key) => {
                    self.send_graphics_reply(&cmd, Ok(()));
                }
                Pending::Frame(key, cmd, _) | Pending::Command(key, cmd) if !image_exists(key) => {
                    self.send_graphics_reply(&cmd, Err(NOT_FOUND));
                }
                Pending::Image(key, cmd, task) => match decode(task) {
                    Ok(result) => self.finish_image(key, &cmd, result),
                    Err(task) => {
                        self.graphics.pending.push_front(Pending::Image(key, cmd, task));
                        return false;
                    }
                },
                Pending::Frame(key, cmd, task) => match decode(task) {
                    Ok(result) => {
                        let result = result.and_then(|data| self.load_frame(key, &cmd, data));
                        self.send_graphics_reply(&cmd, result);
                    }
                    Err(task) => {
                        self.graphics.pending.push_front(Pending::Frame(key, cmd, task));
                        return false;
                    }
                },
                Pending::Command(key, cmd) => self.apply_animation_command(key, &cmd),
                Pending::Reply(reply) => self.queue_reply(&reply),
            }
        }
        true
    }

    fn finish_image(
        &mut self,
        key: u64,
        cmd: &GraphicsCommand,
        result: Result<ImageData, GraphicsError>,
    ) {
        let (data, result) = match result {
            Ok(data) => (Some(Arc::new(data)), Ok(())),
            Err(e) => (None, Err(e)),
        };
        if let Some(grid) = self.grid_with_image(key) {
            grid.update_graphics(|store| match data {
                Some(data) => store.set_image_data(key, data),
                None => store.remove_image(key),
            });
        }
        self.send_graphics_reply(cmd, result);
    }

    fn grid_with_image(&mut self, key: u64) -> Option<&mut Grid> {
        [&mut self.grid, &mut self.alt_grid]
            .into_iter()
            .find(|grid| grid.graphics.as_ref().is_some_and(|g| g.contains(key)))
    }

    /// The image a command refers to by id or number.
    fn find_image(&self, cmd: &GraphicsCommand) -> Result<ImageRef, GraphicsError> {
        let store = self.active_grid().graphics.as_ref().ok_or(NOT_FOUND)?;
        let id = match cmd.image_number {
            0 => cmd.image_id,
            number => store.id_for_number(number).ok_or(NOT_FOUND)?,
        };
        store.image_by_id(id).ok_or(NOT_FOUND)
    }

    fn load_frame(
        &mut self,
        key: u64,
        cmd: &GraphicsCommand,
        data: ImageData,
    ) -> Result<(), GraphicsError> {
        let limit = self.graphics.limit;
        let grid = self.grid_with_image(key).ok_or(NOT_FOUND)?;
        let mut result = Ok(());
        grid.update_graphics(|store| {
            let (loaded, damage) = store.load_frame(key, cmd, data, limit);
            result = loaded;
            damage
        });
        result
    }

    /// Handles `a=a`, `a=c` and `d=f`.
    fn run_animation_command(&mut self, cmd: &GraphicsCommand) {
        match check_supported(cmd).and_then(|()| self.find_image(cmd)) {
            Err(e) => self.reply_graphics(cmd, Err(e)),
            Ok(image) if self.graphics.pending.is_empty() => {
                self.apply_animation_command(image.key, cmd);
            }
            Ok(image) => self.graphics.pending.push_back(Pending::Command(image.key, *cmd)),
        }
    }

    fn apply_animation_command(&mut self, key: u64, cmd: &GraphicsCommand) {
        let mut result = Err(NOT_FOUND);
        if let Some(grid) = self.grid_with_image(key) {
            grid.update_graphics(|store| {
                let damage = match cmd.action {
                    Some(Action::Control) => store.control_animation(key, cmd, Instant::now()),
                    Some(Action::Compose) => store.compose_frames(key, cmd),
                    _ => Ok(store.delete_frame(key, cmd.rows, cmd.delete == Some(b'F'))),
                };
                match damage {
                    Ok(rows) => {
                        result = Ok(());
                        rows
                    }
                    Err(e) => {
                        result = Err(e);
                        None
                    }
                }
            });
        }
        // Control and deletion produce no data, so like in kitty only their failures are reported.
        if result.is_err() || cmd.action == Some(Action::Compose) {
            self.send_graphics_reply(cmd, result);
        }
    }

    /// Applies changed settings, removing images that are no longer allowed.
    pub fn apply_graphics_config(&mut self, config: &GraphicsConfig) {
        self.graphics.enabled = config.enabled();
        self.graphics.limit = config.screen_limit_bytes();
        let limit = if config.enabled() { self.graphics.limit } else { 0 };
        if !config.enabled() {
            self.graphics.upload = None;
            self.graphics.pending.clear();
        }
        for grid in [&mut self.grid, &mut self.alt_grid] {
            if grid.graphics.is_some() {
                grid.update_graphics(|store| store.make_room(0, None, limit).1);
            }
        }
    }

    /// Discards every image, including those still being received or decoded.
    pub(super) fn reset_graphics(&mut self) {
        self.graphics.upload = None;
        self.graphics.pending.clear();
        self.grid.graphics = None;
        self.alt_grid.graphics = None;
    }

    /// Handles `a=p`. Returns the id of the displayed image.
    fn display_stored_image(&mut self, cmd: &GraphicsCommand) -> Result<u32, GraphicsError> {
        check_supported(cmd)?;
        let image = self.find_image(cmd)?;
        let geometry = self.resolve_geometry(cmd, (image.width, image.height))?;
        let id = match cmd.image_number {
            0 => cmd.image_id,
            number => {
                let store = self.active_grid().graphics.as_ref();
                store.and_then(|g| g.id_for_number(number)).ok_or(NOT_FOUND)?
            }
        };
        self.place_image(&GraphicsCommand { image_id: id, ..*cmd }, image.key, geometry);
        Ok(id)
    }

    fn resolve_geometry(
        &self,
        cmd: &GraphicsCommand,
        (width, height): (u32, u32),
    ) -> Result<PlacementGeometry, GraphicsError> {
        let image = ImageRef { key: 0, width, height };
        PlacementGeometry::resolve(cmd, image, self.cell_width_px, self.cell_height_px)
    }

    fn place_image(
        &mut self,
        cmd: &GraphicsCommand,
        image_key: u64,
        geometry: PlacementGeometry,
    ) {
        self.disarm_resize_prompt_sync();
        self.on_printable_output();
        let bg = self.current_bg;
        let grid = self.active_grid_mut();
        grid.clamp_cursor();
        let col = grid.cursor.x.min(grid.width.saturating_sub(1));
        let mut top = grid.cursor.y as i64;
        let mut clip_top = i64::MIN;

        if !cmd.keep_cursor {
            // Make room first, so the image is anchored to rows that already exist.
            let scrolled = advance_cursor(grid, col, &geometry, bg);
            top -= scrolled as i64;
            // Only a full-screen scroll feeds the scrollback; a partial region cuts the image off.
            let full_screen = grid.scroll_region_top == 0
                && grid.scroll_region_bottom + 1 >= grid.height;
            if scrolled > 0 && !full_screen {
                clip_top = grid.scroll_region_top as i64;
            }
        }

        let history = grid.scrollback.len() as i64;
        grid.update_graphics(|store| {
            store.place(
                image_key,
                cmd,
                cmd.image_id,
                geometry,
                history + top,
                clip_top.saturating_add(history),
                col,
            )
        });
    }

    fn delete_graphics(&mut self, cmd: &GraphicsCommand) {
        if matches!(cmd.delete, Some(b'f' | b'F')) {
            self.run_animation_command(cmd);
            return;
        }
        let grid = self.active_grid_mut();
        if grid.graphics.is_none() {
            return;
        }
        let history = grid.scrollback.len() as i64;
        let screen = history..history + grid.height as i64;
        let cursor_row = history + grid.cursor.y as i64;
        let cursor_col = grid.cursor.x.min(grid.width.saturating_sub(1));
        // Protocol cell coordinates are 1-based.
        let row = (cmd.src_y > 0).then(|| history + i64::from(cmd.src_y) - 1);
        let col = (cmd.src_x > 0).then(|| cmd.src_x as usize - 1);
        let selector = cmd.delete.unwrap_or(b'a');
        let free = selector.is_ascii_uppercase();
        let cmd = *cmd;

        grid.update_graphics(|store| {
            let on_placement = cmd.placement_id;
            let by_id = |store: &mut GraphicsStore, id: u32| {
                if id == 0 {
                    return None;
                }
                let damage = store.remove_placements(|_, p| {
                    p.image_id == id && (on_placement == 0 || p.placement_id == on_placement)
                });
                if free {
                    store.free_unplaced_images(|image| image == id);
                }
                damage
            };
            type Rows = Range<i64>;
            type Placement = crate::graphics::store::Placement;
            let remove = |store: &mut GraphicsStore, matches: &dyn Fn(&Rows, &Placement) -> bool| {
                if free {
                    store.remove_placements_and_images(|rows, p| matches(&rows, p))
                } else {
                    store.remove_placements(|rows, p| matches(&rows, p))
                }
            };

            match selector.to_ascii_lowercase() {
                b'a' => remove(store, &|rows, _| {
                    rows.start < screen.end && rows.end > screen.start
                }),
                b'i' => by_id(store, cmd.image_id),
                b'n' => {
                    let id = store.id_for_number(cmd.image_number)?;
                    by_id(store, id)
                }
                b'c' => remove(store, &|rows, p| {
                    placement_at(rows, p, Some(cursor_row), Some(cursor_col))
                }),
                b'p' | b'q' if row.is_none() || col.is_none() => None,
                b'p' => remove(store, &|rows, p| placement_at(rows, p, row, col)),
                b'q' => remove(store, &|rows, p| {
                    p.z_index == cmd.z_index && placement_at(rows, p, row, col)
                }),
                b'x' if col.is_some() => remove(store, &|rows, p| placement_at(rows, p, None, col)),
                b'y' if row.is_some() => remove(store, &|rows, p| placement_at(rows, p, row, None)),
                b'z' => remove(store, &|_, p| p.z_index == cmd.z_index),
                b'r' => {
                    let ids = cmd.src_x.max(1)..=cmd.src_y;
                    let damage = store.remove_placements(|_, p| ids.contains(&p.image_id));
                    if free {
                        store.free_unplaced_images(|id| ids.contains(&id));
                    }
                    damage
                }
                _ => None,
            }
        });
    }

    /// Replies to a command, after those that are still waiting.
    fn reply_graphics(&mut self, cmd: &GraphicsCommand, result: Result<(), GraphicsError>) {
        if let Some(reply) = graphics_reply(cmd, result) {
            if self.graphics.pending.is_empty() {
                self.queue_reply(&reply);
            } else {
                self.graphics.pending.push_back(Pending::Reply(reply));
            }
        }
    }

    /// Replies to a command whose turn it is.
    fn send_graphics_reply(&mut self, cmd: &GraphicsCommand, result: Result<(), GraphicsError>) {
        if let Some(reply) = graphics_reply(cmd, result) {
            self.queue_reply(&reply);
        }
    }

    /// Replies to a feature query. `features` was checked to hold nothing but known keys with
    /// numbers or single letters.
    fn reply_features(&mut self, cmd: &GraphicsCommand, features: &str) {
        if cmd.image_id == 0 || cmd.quiet_level() >= 1 {
            return;
        }
        let separator = if features.is_empty() { "" } else { "," };
        let reply = format!("\x1b_Gi={}{separator}{features};OK\x1b\\", cmd.image_id).into_bytes();
        if self.graphics.pending.is_empty() {
            self.queue_reply(&reply);
        } else {
            self.graphics.pending.push_back(Pending::Reply(reply));
        }
    }
}

/// The reply to a command, unless it is not wanted. Replies contain only numbers and fixed text:
/// nothing received is ever echoed back.
fn graphics_reply(cmd: &GraphicsCommand, result: Result<(), GraphicsError>) -> Option<Vec<u8>> {
    if cmd.image_id == 0 && cmd.image_number == 0 {
        return None;
    }
    let silenced_from = if result.is_ok() { 1 } else { 2 };
    if cmd.quiet_level() >= silenced_from {
        return None;
    }
    let mut reply = Vec::with_capacity(64);
    let mut separator = "\x1b_G";
    for (key, value) in [
        ('i', cmd.image_id),
        ('I', cmd.image_number),
        ('p', cmd.placement_id),
    ] {
        if value != 0 {
            let _ = write!(reply, "{separator}{key}={value}");
            separator = ",";
        }
    }
    let _ = match result {
        Ok(()) => write!(reply, ";OK\x1b\\"),
        Err(e) => write!(reply, ";{}:{}\x1b\\", e.code, e.message),
    };
    Some(reply)
}

/// Evicts images until all of them together fit in `limit` bytes. Images that are not displayed go
/// first, then those on hidden screens, then the rest; oldest first within each group. `terminals`
/// says for each terminal whether it is visible. Returns whether any image was evicted.
pub fn enforce_total_limit(terminals: &mut [(&mut Terminal, bool)], limit: usize) -> bool {
    // What the worker or a renderer still holds on to is bounded separately. Counting it here could
    // evict one image after another without freeing anything.
    let stored = |grid: &Grid| grid.graphics.as_ref().map_or(0, |g| g.total_bytes());
    let total: usize = terminals.iter().map(|(t, _)| stored(&t.grid) + stored(&t.alt_grid)).sum();
    let mut excess = total.saturating_sub(limit);
    let mut evicted = false;
    while excess > 0 {
        let mut first: Option<((bool, bool, u64), usize, bool)> = None;
        for (index, (terminal, visible)) in terminals.iter().enumerate() {
            for alt in [false, true] {
                let grid = if alt { &terminal.alt_grid } else { &terminal.grid };
                let candidate = grid.graphics.as_ref().and_then(|g| g.eviction_candidate(None));
                if let Some((placed, key)) = candidate {
                    let shown = placed && *visible && alt == terminal.is_alt_screen;
                    let order = (placed, shown, key);
                    if first.is_none_or(|(best, ..)| order < best) {
                        first = Some((order, index, alt));
                    }
                }
            }
        }
        let Some(((.., key), index, alt)) = first else {
            break;
        };
        let terminal = &mut terminals[index].0;
        let grid = if alt { &mut terminal.alt_grid } else { &mut terminal.grid };
        grid.update_graphics(|store| {
            let before = store.total_bytes();
            let damage = store.remove_image(key);
            excess = excess.saturating_sub(before - store.total_bytes());
            damage
        });
        evicted = true;
    }
    evicted
}

/// Moves the cursor past an image placed at it: to the cell after the image on its last row,
/// scrolling as needed. Returns the number of rows scrolled.
fn advance_cursor(
    grid: &mut Grid,
    col: usize,
    geometry: &PlacementGeometry,
    bg: crate::screen::cell::Color,
) -> usize {
    let last_row = grid.height.saturating_sub(1);
    let region_bottom = grid.scroll_region_bottom.min(last_row);
    let inside = (grid.scroll_region_top..=region_bottom).contains(&grid.cursor.y);

    let mut x = col + geometry.cols as usize;
    let mut y = grid.cursor.y + geometry.rows as usize - 1;
    if x >= grid.width {
        x = 0;
        y += 1;
    }
    let mut scrolled = 0;
    if inside {
        let region_height = region_bottom - grid.scroll_region_top + 1;
        let overflow = y.saturating_sub(region_bottom);
        // `scroll` moves at most one region height at a time.
        while region_height > 1 && scrolled < overflow {
            let step = (overflow - scrolled).min(region_height);
            grid.scroll(step as i32, bg);
            scrolled += step;
        }
        y = y.min(region_bottom);
    }
    grid.cursor.x = x;
    grid.cursor.y = y.min(last_row);
    scrolled
}
