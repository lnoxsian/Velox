//! Support for more than one `wl_seat`.
//!
//! `WaylandState` keeps the devices of the *active* seat, the one used last, in its own fields.
//! Every other seat waits in `WaylandState::inactive_seats` and trades places with the active one
//! as soon as it is used. Serials are only valid on the seat that issued them, so serials, devices
//! and selections always move together.

use super::clipboard::{self, OfferOwner, OwnSelection};
use super::keyboard::XkbHandler;
use super::{PlatformEvent, WaylandState};
use crate::window::event::ModifiersState;
use std::mem::swap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use wayland_client::protocol::{
    wl_data_device, wl_data_offer, wl_data_source, wl_keyboard, wl_pointer, wl_seat,
};
use wayland_client::{Proxy, QueueHandle};
use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1;
use wayland_protocols::wp::primary_selection::zv1::client::{
    zwp_primary_selection_device_v1, zwp_primary_selection_offer_v1,
    zwp_primary_selection_source_v1,
};

/// Devices, serials and selections of a seat that is not the active one.
#[derive(Default)]
pub struct SeatState {
    pub global_name: Option<u32>,
    pub seat: Option<wl_seat::WlSeat>,
    pub pointer: Option<wl_pointer::WlPointer>,
    pub cursor_shape_device: Option<wp_cursor_shape_device_v1::WpCursorShapeDeviceV1>,
    pub pointer_inside: bool,
    pub pointer_enter_serial: u32,
    pub pointer_button_serial: u32,
    pub keyboard: Option<wl_keyboard::WlKeyboard>,
    pub keyboard_focused: bool,
    pub xkb_handler: XkbHandler,
    pub modifiers: ModifiersState,
    pub last_input_serial: u32,
    pub data_device: Option<wl_data_device::WlDataDevice>,
    pub selection_offer: Option<wl_data_offer::WlDataOffer>,
    pub selection_mime_types: Vec<String>,
    pub data_source: Option<wl_data_source::WlDataSource>,
    pub awaiting_selection_acks: u32,
    pub primary_device: Option<zwp_primary_selection_device_v1::ZwpPrimarySelectionDeviceV1>,
    pub primary_offer: Option<zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1>,
    pub primary_mime_types: Vec<String>,
    pub primary_source: Option<zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1>,
    pub awaiting_primary_acks: u32,
}

impl SeatState {
    /// Destroys every protocol object of the seat.
    pub fn release(self) {
        if let Some(offer) = self.selection_offer {
            offer.destroy();
        }
        if let Some(source) = self.data_source {
            destroy_data_source(source);
        }
        if let Some(offer) = self.primary_offer {
            offer.destroy();
        }
        if let Some(source) = self.primary_source {
            destroy_primary_source(source);
        }
        if let Some(device) = self.primary_device {
            device.destroy();
        }
        if let Some(device) = self.data_device {
            release_data_device(device);
        }
        if let Some(device) = self.cursor_shape_device {
            device.destroy();
        }
        if let Some(pointer) = self.pointer {
            release_pointer(pointer);
        }
        if let Some(keyboard) = self.keyboard {
            release_keyboard(keyboard);
        }
        if let Some(seat) = self.seat
            && seat.version() >= 5
        {
            seat.release();
        }
    }
}

pub(super) fn destroy_data_source(source: wl_data_source::WlDataSource) {
    if let Some(own) = source.data::<OwnSelection>() {
        own.revoke();
    }
    source.destroy();
}

pub(super) fn destroy_primary_source(
    source: zwp_primary_selection_source_v1::ZwpPrimarySelectionSourceV1,
) {
    if let Some(own) = source.data::<OwnSelection>() {
        own.revoke();
    }
    source.destroy();
}

pub(super) fn release_data_device(device: wl_data_device::WlDataDevice) {
    if device.version() >= 2 {
        device.release();
    }
}

fn release_pointer(pointer: wl_pointer::WlPointer) {
    if pointer.version() >= 3 {
        pointer.release();
    }
}

fn release_keyboard(keyboard: wl_keyboard::WlKeyboard) {
    if keyboard.version() >= 3 {
        keyboard.release();
    }
}

impl WaylandState {
    /// Exchanges the active seat's fields with `other`, without any side effects.
    fn swap_seat(&mut self, other: &mut SeatState) {
        swap(&mut self.seat_global_name, &mut other.global_name);
        swap(&mut self.seat, &mut other.seat);
        swap(&mut self.pointer, &mut other.pointer);
        swap(&mut self.cursor_shape_device, &mut other.cursor_shape_device);
        swap(&mut self.pointer_inside, &mut other.pointer_inside);
        swap(&mut self.pointer_enter_serial, &mut other.pointer_enter_serial);
        swap(&mut self.pointer_button_serial, &mut other.pointer_button_serial);
        swap(&mut self.keyboard, &mut other.keyboard);
        swap(&mut self.keyboard_focused, &mut other.keyboard_focused);
        swap(&mut self.xkb_handler, &mut other.xkb_handler);
        swap(&mut self.modifiers, &mut other.modifiers);
        swap(&mut self.last_input_serial, &mut other.last_input_serial);
        swap(&mut self.data_device, &mut other.data_device);
        swap(&mut self.current_selection_offer, &mut other.selection_offer);
        swap(&mut self.current_data_source, &mut other.data_source);
        swap(
            &mut self.awaiting_self_selection_acks,
            &mut other.awaiting_selection_acks,
        );
        swap(&mut self.primary_selection_device, &mut other.primary_device);
        swap(&mut self.current_primary_offer, &mut other.primary_offer);
        swap(&mut self.current_primary_source, &mut other.primary_source);
        swap(
            &mut self.awaiting_self_primary_acks,
            &mut other.awaiting_primary_acks,
        );
        if let Ok(mut mimes) = self.active_mime_types.write() {
            swap(&mut *mimes, &mut other.selection_mime_types);
        }
        if let Ok(mut offer) = self.active_offer.write() {
            *offer = self.current_selection_offer.clone();
        }
        if let Ok(mut mimes) = self.active_primary_mime_types.write() {
            swap(&mut *mimes, &mut other.primary_mime_types);
        }
        if let Ok(mut offer) = self.active_primary_offer.write() {
            *offer = self.current_primary_offer.clone();
        }
    }

    /// Runs `f` once per seat, with that seat's fields in place of the active one's.
    pub(super) fn with_each_seat(&mut self, mut f: impl FnMut(&mut Self)) {
        f(self);
        for mut seat in std::mem::take(&mut self.inactive_seats) {
            self.swap_seat(&mut seat);
            f(self);
            self.swap_seat(&mut seat);
            self.inactive_seats.push(seat);
        }
    }

    /// Makes the seat matching `is_target` active. Returns `false` if there is none.
    pub(super) fn activate_seat(&mut self, is_target: impl Fn(&SeatState) -> bool) -> bool {
        let Some(index) = self.inactive_seats.iter().position(is_target) else {
            return false;
        };
        let prev_mods = self.modifiers;
        let mut seat = self.inactive_seats.swap_remove(index);
        self.swap_seat(&mut seat);
        self.inactive_seats.push(seat);
        self.active_seat_changed(prev_mods);
        true
    }

    /// Brings the state shared between seats in line with the newly active one.
    fn active_seat_changed(&mut self, prev_mods: ModifiersState) {
        self.scroll_state.reset();
        self.scroll_accumulator_y = 0.0;
        self.last_applied_cursor = None;
        self.last_applied_cursor_serial = 0;
        if self.pointer_inside {
            if self.cursor_visible {
                self.apply_current_cursor(self.pointer_enter_serial);
            } else {
                self.hide_current_cursor(self.pointer_enter_serial);
            }
        }
        self.sync_clipboard_ownership();
        self.sync_primary_ownership();
        if self.modifiers != prev_mods {
            self.events
                .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
        }
    }

    /// Registers a seat announced by the compositor. The first one becomes active.
    pub(super) fn add_seat(&mut self, name: u32, seat: wl_seat::WlSeat, qh: &QueueHandle<Self>) {
        let mut entry = SeatState {
            global_name: Some(name),
            data_device: self
                .data_device_manager
                .as_ref()
                .map(|mgr| mgr.get_data_device(&seat, qh, ())),
            primary_device: self
                .primary_selection_manager
                .as_ref()
                .map(|mgr| mgr.get_device(&seat, qh, ())),
            seat: Some(seat),
            ..SeatState::default()
        };
        if self.seat.is_none() {
            self.swap_seat(&mut entry);
        } else {
            self.inactive_seats.push(entry);
        }
    }

    /// Drops the seat with global `name`. Returns `false` if there is none.
    pub(super) fn remove_seat(&mut self, name: u32) -> bool {
        if let Some(index) = self
            .inactive_seats
            .iter()
            .position(|s| s.global_name == Some(name))
        {
            self.inactive_seats.swap_remove(index).release();
            return true;
        }
        if self.seat_global_name != Some(name) {
            return false;
        }

        let prev_mods = self.modifiers;
        let next = self
            .inactive_seats
            .iter()
            .position(|s| s.keyboard_focused)
            .or((!self.inactive_seats.is_empty()).then_some(0));
        let mut removed = match next {
            Some(index) => self.inactive_seats.swap_remove(index),
            None => SeatState::default(),
        };
        self.swap_seat(&mut removed);
        removed.release();
        self.active_repeat = None;
        self.reset_dnd_offer();
        self.active_seat_changed(prev_mods);
        true
    }

    /// Destroys the protocol objects of all seats, for when the window closes.
    pub(super) fn release_all_seats(&mut self) {
        let mut active = SeatState::default();
        self.swap_seat(&mut active);
        active.release();
        for seat in std::mem::take(&mut self.inactive_seats) {
            seat.release();
        }
    }

    /// Creates or releases the pointer and keyboard of `seat` to match its capabilities.
    pub(super) fn update_seat_capabilities(
        &mut self,
        seat: &wl_seat::WlSeat,
        caps: wl_seat::Capability,
        qh: &QueueHandle<Self>,
    ) {
        if self.seat.as_ref() == Some(seat) {
            let prev_mods = self.modifiers;
            self.sync_seat_devices(seat, caps, qh);
            if self.pointer.is_none() {
                self.last_applied_cursor = None;
                self.last_applied_cursor_serial = 0;
                self.scroll_state.reset();
                self.scroll_accumulator_y = 0.0;
            }
            if self.keyboard.is_none() {
                self.active_repeat = None;
            }
            if self.modifiers != prev_mods {
                self.events
                    .push_back(PlatformEvent::ModifiersChanged(self.modifiers));
            }
        } else if let Some(index) = self
            .inactive_seats
            .iter()
            .position(|s| s.seat.as_ref() == Some(seat))
        {
            let mut entry = self.inactive_seats.swap_remove(index);
            self.swap_seat(&mut entry);
            self.sync_seat_devices(seat, caps, qh);
            self.swap_seat(&mut entry);
            self.inactive_seats.push(entry);
        }
    }

    fn sync_seat_devices(
        &mut self,
        seat: &wl_seat::WlSeat,
        caps: wl_seat::Capability,
        qh: &QueueHandle<Self>,
    ) {
        if caps.contains(wl_seat::Capability::Pointer) {
            if self.pointer.is_none() {
                let pointer = seat.get_pointer(qh, ());
                if let Some(mgr) = &self.cursor_shape_manager {
                    if let Some(old_dev) = self.cursor_shape_device.take() {
                        old_dev.destroy();
                    }
                    self.cursor_shape_device = Some(mgr.get_pointer(&pointer, qh, ()));
                }
                self.pointer = Some(pointer);
            }
        } else {
            self.pointer_inside = false;
            self.pointer_enter_serial = 0;
            self.pointer_button_serial = 0;
            if let Some(dev) = self.cursor_shape_device.take() {
                dev.destroy();
            }
            if let Some(pointer) = self.pointer.take() {
                release_pointer(pointer);
            }
        }

        if caps.contains(wl_seat::Capability::Keyboard) {
            if self.keyboard.is_none() {
                self.keyboard = Some(seat.get_keyboard(qh, ()));
            }
        } else if let Some(keyboard) = self.keyboard.take() {
            self.keyboard_focused = false;
            self.last_input_serial = 0;
            self.modifiers = ModifiersState::empty();
            self.xkb_handler.reset_compose();
            release_keyboard(keyboard);
        }
    }

    pub(super) fn any_keyboard_focused(&self) -> bool {
        self.keyboard_focused || self.inactive_seats.iter().any(|s| s.keyboard_focused)
    }

    /// Updates clipboard ownership for the offer described by `active_mime_types`.
    pub(super) fn sync_clipboard_ownership(&mut self) {
        let owner = self
            .active_mime_types
            .read()
            .map_or(OfferOwner::Foreign, |mimes| clipboard::offer_owner(&mimes));
        match resolve_own_text(
            owner,
            &mut self.awaiting_self_selection_acks,
            self.current_data_source
                .as_ref()
                .and_then(|s| s.data::<OwnSelection>()),
        ) {
            Some(text) => {
                if let Ok(mut lock) = self.clipboard_text.write() {
                    *lock = text;
                }
                self.owns_clipboard.store(true, Ordering::Release);
            }
            None => self.clear_cached_clipboard(),
        }
    }

    /// Updates primary selection ownership for the offer described by `active_primary_mime_types`.
    pub(super) fn sync_primary_ownership(&mut self) {
        let owner = self
            .active_primary_mime_types
            .read()
            .map_or(OfferOwner::Foreign, |mimes| clipboard::offer_owner(&mimes));
        match resolve_own_text(
            owner,
            &mut self.awaiting_self_primary_acks,
            self.current_primary_source
                .as_ref()
                .and_then(|s| s.data::<OwnSelection>()),
        ) {
            Some(text) => {
                if let Ok(mut lock) = self.primary_text.write() {
                    *lock = text;
                }
                self.owns_primary.store(true, Ordering::Release);
            }
            None => self.clear_cached_primary(),
        }
    }
}

/// Returns the text to paste without asking the compositor, if the selection is this process's own.
///
/// `awaiting_acks` counts selections we set that the compositor has not announced yet.
fn resolve_own_text(
    owner: OfferOwner,
    awaiting_acks: &mut u32,
    source: Option<&OwnSelection>,
) -> Option<Arc<String>> {
    match owner {
        OfferOwner::Own(text) => {
            *awaiting_acks = awaiting_acks.saturating_sub(1);
            Some(text)
        }
        // Copied twice in a row: this announces the older text, and the newer one is on its way.
        OfferOwner::OwnStale if *awaiting_acks > 0 => {
            *awaiting_acks -= 1;
            source.map(|own| Arc::clone(&own.text))
        }
        OfferOwner::OwnStale | OfferOwner::Foreign => {
            *awaiting_acks = 0;
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_resolve_own_text_ignores_stale_and_foreign_offers() {
        let text = |s: &str| Arc::new(s.to_string());
        let newer = OwnSelection::new(text("newer"));

        // Announced again on refocus, long after the first acknowledgement.
        let mut acks = 0;
        let own = OfferOwner::Own(text("mine"));
        assert_eq!(resolve_own_text(own, &mut acks, None), Some(text("mine")));

        // Two quick copies: the older announcement must not replace the newer text.
        let mut acks = 2;
        assert_eq!(
            resolve_own_text(OfferOwner::OwnStale, &mut acks, Some(&newer)),
            Some(text("newer"))
        );
        assert_eq!(acks, 1);

        // A rejected copy leaves an acknowledgement pending; another client's text still wins.
        assert_eq!(
            resolve_own_text(OfferOwner::Foreign, &mut acks, Some(&newer)),
            None
        );
        assert_eq!(acks, 0);
        assert_eq!(
            resolve_own_text(OfferOwner::OwnStale, &mut acks, Some(&newer)),
            None
        );
    }

    #[test]
    fn test_activating_a_seat_moves_its_serials_and_modifiers() {
        let mut state = WaylandState::new(800, 600);
        state.last_input_serial = 11;
        state.modifiers = ModifiersState::CONTROL;
        state.inactive_seats.push(SeatState {
            global_name: Some(7),
            last_input_serial: 22,
            selection_mime_types: vec!["text/plain".to_string()],
            ..SeatState::default()
        });

        assert!(!state.activate_seat(|s| s.global_name == Some(8)));
        assert!(state.activate_seat(|s| s.global_name == Some(7)));
        assert_eq!(state.last_input_serial, 22);
        assert_eq!(state.active_mime_types.read().unwrap().len(), 1);
        assert_eq!(state.inactive_seats[0].last_input_serial, 11);
        assert!(matches!(
            state.events.pop_front(),
            Some(PlatformEvent::ModifiersChanged(m)) if m.is_empty()
        ));

        // Removing the active seat hands over to the remaining one.
        assert!(state.remove_seat(7));
        assert_eq!(state.last_input_serial, 11);
        assert!(state.inactive_seats.is_empty());
        assert!(!state.remove_seat(7));
    }
}
