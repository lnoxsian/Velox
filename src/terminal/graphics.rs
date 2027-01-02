//! Kitty graphics protocol handling: uploads, placement, deletion and replies.
//!
//! Only in-band transmission is supported. File and shared-memory transfers are refused, so
//! terminal output can never make Velox read or delete files.

use super::terminal::Terminal;
use crate::graphics::base64::Base64Decoder;
use crate::graphics::command::{Action, GraphicsCommand};
use crate::graphics::decode::{decode_image, payload_limit};
use crate::graphics::store::{GraphicsStore, PlacementGeometry, placement_at};
use crate::graphics::{GraphicsError, ImageData};
use crate::screen::grid::Grid;
use std::io::Write;
use std::ops::Range;
use std::sync::Arc;

const BAD_BASE64: GraphicsError = GraphicsError::invalid("invalid base64 data");
const TOO_MUCH_DATA: GraphicsError = GraphicsError::new("EFBIG", "too much data");
const NOT_FOUND: GraphicsError = GraphicsError::new("ENOENT", "image not found");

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

    fn finish(mut self) -> Result<ImageData, GraphicsError> {
        if self.error.is_none() && self.decoder.finish(&mut self.data).is_err() {
            self.fail(BAD_BASE64);
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        let cmd = &self.cmd;
        decode_image(
            cmd.format.unwrap_or_default(),
            cmd.zlib,
            cmd.data_width,
            cmd.data_height,
            &self.data,
        )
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
        let (control, payload) = match command.iter().position(|&b| b == b';') {
            Some(i) => (&command[..i], &command[i + 1..]),
            None => (command, &[][..]),
        };
        let cmd = match GraphicsCommand::parse(control) {
            Ok(cmd) => cmd,
            Err((cmd, error)) => {
                self.graphics_upload = None;
                self.reply_graphics(&cmd, Err(error));
                return;
            }
        };

        if let Some(mut upload) = self.graphics_upload.take()
            && cmd.continues(&upload.cmd)
        {
            upload.cmd.quiet = cmd.quiet.or(upload.cmd.quiet);
            self.receive_chunk(upload, payload, cmd.more);
            return;
        }

        match cmd.action.unwrap_or_default() {
            Action::Transmit | Action::TransmitAndDisplay | Action::Query => {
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
            Action::Animation => {
                let error = GraphicsError::invalid("animation is not supported");
                self.reply_graphics(&cmd, Err(error));
            }
        }
    }

    /// Discards a partially received image.
    pub(crate) fn abort_graphics_upload(&mut self) {
        self.graphics_upload = None;
    }

    fn receive_chunk(&mut self, mut upload: Box<GraphicsUpload>, payload: &[u8], more: bool) {
        upload.append(payload);
        if more {
            self.graphics_upload = Some(upload);
            return;
        }
        let mut cmd = upload.cmd;
        let result = upload
            .finish()
            .and_then(|image| self.accept_image(&mut cmd, Arc::new(image)));
        self.reply_graphics(&cmd, result);
    }

    fn accept_image(
        &mut self,
        cmd: &mut GraphicsCommand,
        image: Arc<ImageData>,
    ) -> Result<(), GraphicsError> {
        let display = match cmd.action.unwrap_or_default() {
            Action::Query => return Ok(()),
            Action::TransmitAndDisplay => true,
            _ => false,
        };
        // An image that can be neither shown nor referred to later is not worth keeping.
        if !display && cmd.image_id == 0 && cmd.image_number == 0 {
            return Ok(());
        }
        let geometry = display
            .then(|| self.resolve_geometry(cmd, &image))
            .transpose()?;
        let grid = self.active_grid_mut();
        if cmd.image_number != 0 {
            cmd.image_id = grid.graphics.as_ref().map_or(1 << 31, |g| g.allocate_id());
        }
        let (id, number, data) = (cmd.image_id, cmd.image_number, Arc::clone(&image));
        grid.update_graphics(|store| store.insert_image(id, number, data));
        if let Some(geometry) = geometry {
            self.place_image(cmd, image, geometry);
        }
        Ok(())
    }

    /// Handles `a=p`. Returns the id of the displayed image.
    fn display_stored_image(&mut self, cmd: &GraphicsCommand) -> Result<u32, GraphicsError> {
        check_supported(cmd)?;
        let store = self.active_grid().graphics.as_ref().ok_or(NOT_FOUND)?;
        let id = match cmd.image_number {
            0 => cmd.image_id,
            number => store.id_for_number(number).ok_or(NOT_FOUND)?,
        };
        let image = store.image_by_id(id).ok_or(NOT_FOUND)?;
        let geometry = self.resolve_geometry(cmd, &image)?;
        self.place_image(&GraphicsCommand { image_id: id, ..*cmd }, image, geometry);
        Ok(id)
    }

    fn resolve_geometry(
        &self,
        cmd: &GraphicsCommand,
        image: &ImageData,
    ) -> Result<PlacementGeometry, GraphicsError> {
        PlacementGeometry::resolve(cmd, image, self.cell_width_px, self.cell_height_px)
    }

    fn place_image(
        &mut self,
        cmd: &GraphicsCommand,
        image: Arc<ImageData>,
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
                image,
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
                // `f` deletes animation frames, which are never stored.
                _ => None,
            }
        });
    }

    /// Replies contain only numbers and fixed text: nothing received is ever echoed back.
    fn reply_graphics(&mut self, cmd: &GraphicsCommand, result: Result<(), GraphicsError>) {
        if cmd.image_id == 0 && cmd.image_number == 0 {
            return;
        }
        let silenced_from = if result.is_ok() { 1 } else { 2 };
        if cmd.quiet_level() >= silenced_from {
            return;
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
        self.send_to_shell(&reply);
    }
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
