use crate::{
    Action, App, Bounds, Entity, FocusHandle, FocusId, Pixels, Subscription, WeakFocusHandle,
    Window, window::AnyObserver,
};
use smallvec::SmallVec;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusGeneration(u64);

impl FocusGeneration {
    pub(super) const INITIAL: Self = Self(0);

    fn advance(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// The focused element to scroll into view during the next prepaint, by each
/// container that scrolls around it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) enum FocusReveal {
    #[default]
    Idle,
    /// The focused element has not been prepainted yet.
    Pending,
    /// Where it is now, after the containers prepainted so far scrolled.
    Found(Bounds<Pixels>),
}

pub(super) type AnyWindowFocusListener =
    Box<dyn FnMut(&WindowFocusEvent, &mut Window, &mut App) -> bool + 'static>;

pub(crate) struct WindowFocusEvent {
    previous_focus_path: SmallVec<[FocusId; 8]>,
    current_focus_path: SmallVec<[FocusId; 8]>,
}

impl WindowFocusEvent {
    pub(crate) fn gained_focus(&self, id: FocusId) -> bool {
        self.previous_focus_path.last() != Some(&id) && self.current_focus_path.last() == Some(&id)
    }

    pub(crate) fn lost_focus(&self, id: FocusId) -> bool {
        self.previous_focus_path.last() == Some(&id) && self.current_focus_path.last() != Some(&id)
    }

    pub(crate) fn is_focus_in(&self, focus_id: FocusId) -> bool {
        !self.previous_focus_path.contains(&focus_id) && self.current_focus_path.contains(&focus_id)
    }

    pub(crate) fn focus_out(&self, id: FocusId, cx: &App) -> Option<FocusOutEvent> {
        if !self.previous_focus_path.contains(&id) || self.current_focus_path.contains(&id) {
            return None;
        }
        Some(FocusOutEvent {
            blurred: cx.weak_focus_handle(*self.previous_focus_path.last()?),
        })
    }
}

/// This is provided when subscribing for `Context::on_focus_out` events.
pub struct FocusOutEvent {
    /// A weak focus handle representing what was blurred.
    pub blurred: WeakFocusHandle,
}

impl FocusId {
    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        window.focus == Some(*self)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        window
            .focused(cx)
            .is_some_and(|focused| self.contains(focused.id, window))
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &App) -> bool {
        let focused = window.focused(cx);
        focused.is_some_and(|focused| focused.id.contains(*self, window))
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub(crate) fn contains(&self, other: Self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focus_contains(*self, other)
    }
}

impl FocusHandle {
    /// Moves the focus to the element associated with this handle.
    pub fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(self, cx)
    }

    /// Obtains whether the element associated with this handle is currently focused.
    pub fn is_focused(&self, window: &Window) -> bool {
        self.id.is_focused(window)
    }

    /// Obtains whether the element associated with this handle contains the focused
    /// element or is itself focused.
    pub fn contains_focused(&self, window: &Window, cx: &App) -> bool {
        self.id.contains_focused(window, cx)
    }

    /// Obtains whether the element associated with this handle is contained within the
    /// focused element or is itself focused.
    pub fn within_focused(&self, window: &Window, cx: &mut App) -> bool {
        self.id.within_focused(window, cx)
    }

    /// Obtains whether this handle contains the given handle in the most recently rendered frame.
    pub fn contains(&self, other: &Self, window: &Window) -> bool {
        self.id.contains(other.id, window)
    }

    /// Obtains whether the element associated with this handle is part of the most recently rendered frame.
    pub fn is_rendered(&self, window: &Window) -> bool {
        window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
            .is_some()
    }

    /// Dispatch an action on the element that rendered this focus handle
    pub fn dispatch_action(&self, action: &dyn Action, window: &mut Window, cx: &mut App) {
        if let Some(node_id) = window
            .rendered_frame
            .dispatch_tree
            .focusable_node_id(self.id)
        {
            window.dispatch_action_on_node(Some(node_id), action, cx)
        }
    }
}

/// Focusable allows users of your view to easily
/// focus it (using window.focus_view(cx, view))
pub trait Focusable: 'static {
    /// Returns the focus handle associated with this view.
    fn focus_handle(&self, cx: &App) -> FocusHandle;
}

impl<V: Focusable> Focusable for Entity<V> {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.read(cx).focus_handle(cx)
    }
}

impl Window {
    pub(crate) fn has_focus_in(&self, ids: &[FocusId]) -> bool {
        self.focus.is_some_and(|id| ids.contains(&id))
    }

    pub(crate) fn focus_generation(&self) -> FocusGeneration {
        self.focus_generation
    }

    pub(crate) fn new_focus_lost_listener(
        &self,
        listener: AnyObserver,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_lost_listeners.insert_pending(listener)
    }

    pub(crate) fn new_focus_listener(
        &self,
        value: AnyWindowFocusListener,
    ) -> (Subscription, impl FnOnce() + use<>) {
        self.focus_listeners.insert_pending(value)
    }

    /// Obtain the currently focused [`FocusHandle`]. If no elements are focused, returns `None`.
    pub fn focused(&self, cx: &App) -> Option<FocusHandle> {
        self.focus.and_then(|id| cx.focus_handle_for_id(id))
    }

    /// While focus-lost listeners are being dispatched, returns the closest ancestor of the
    /// previously focused element that can still receive focus, making it a suitable target
    /// for focus restoration. Returns `None` at all other times, or when no such ancestor exists.
    pub fn focus_lost_restore_target(&self, cx: &App) -> Option<FocusHandle> {
        let (_leaf, ancestors) = self.focus_lost_path.split_last()?;
        ancestors.iter().rev().find_map(|id| {
            self.rendered_frame.dispatch_tree.focusable_node_id(*id)?;
            cx.focus_handle_for_id(*id)
        })
    }

    /// Move focus to the element associated with the given [`FocusHandle`].
    pub fn focus(&mut self, handle: &FocusHandle, cx: &mut App) {
        if !self.focus_enabled || self.focus == Some(handle.id) {
            return;
        }

        self.end_composition_before_focusing_native_view(handle.id, cx);
        self.focus = Some(handle.id);
        self.sync_native_view_focus();
        self.focus_generation.advance();
        self.clear_pending_keystrokes(cx);

        self.refresh();
    }

    /// Remove focus from all elements within this context's window.
    pub fn blur(&mut self, cx: &mut App) {
        self.clear_pending_keystrokes(cx);

        if !self.focus_enabled {
            return;
        }

        if self.focus.is_some() {
            self.focus_generation.advance();
        }
        self.focus = None;
        self.sync_native_view_focus();
        self.refresh();
    }

    /// Blur the window and don't allow anything in it to be focused again.
    pub fn disable_focus(&mut self, cx: &mut App) {
        self.blur(cx);
        self.focus_enabled = false;
    }

    /// Move focus to next tab stop.
    pub fn focus_next(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.next(self.focus.as_ref()) {
            self.focus(&handle, cx);
            self.reveal_focused();
        }
    }

    /// Move focus to previous tab stop.
    pub fn focus_prev(&mut self, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        if let Some(handle) = self.rendered_frame.tab_stops.prev(self.focus.as_ref()) {
            self.focus(&handle, cx);
            self.reveal_focused();
        }
    }

    /// Move focus to the next tab stop inside `scope`, such as a dialog over
    /// the rest of the window, going round within it. From outside `scope`,
    /// focuses the first one after the focused element. Does nothing if
    /// `scope` has no tab stop.
    pub fn focus_next_in(&mut self, scope: &FocusHandle, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        let frame = &mut self.rendered_frame;
        let dispatch_tree = &frame.dispatch_tree;
        let next = frame.tab_stops.next_where(self.focus.as_ref(), |handle| {
            handle.id != scope.id && dispatch_tree.focus_contains(scope.id, handle.id)
        });
        if let Some(handle) = next {
            self.focus(&handle, cx);
            self.reveal_focused();
        }
    }

    /// Move focus to the previous tab stop inside `scope`, going round within
    /// it. See [`Self::focus_next_in`].
    pub fn focus_prev_in(&mut self, scope: &FocusHandle, cx: &mut App) {
        if !self.focus_enabled {
            return;
        }

        let frame = &mut self.rendered_frame;
        let dispatch_tree = &frame.dispatch_tree;
        let prev = frame.tab_stops.prev_where(self.focus.as_ref(), |handle| {
            handle.id != scope.id && dispatch_tree.focus_contains(scope.id, handle.id)
        });
        if let Some(handle) = prev {
            self.focus(&handle, cx);
            self.reveal_focused();
        }
    }

    /// Scrolls the focused element into view in the next frame, as little as
    /// needed, in every container that scrolls around it. [`Self::focus_next`]
    /// and [`Self::focus_prev`] do it.
    pub fn reveal_focused(&mut self) {
        self.focus_reveal = FocusReveal::Pending;
        self.refresh();
    }

    /// Register a listener to be called when the given focus handle or one of its descendants receives focus.
    /// This does not fire if the given focus handle - or one of its descendants - was previously focused.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_in(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(&mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if event.is_focus_in(focus_id) {
                    listener(window, cx);
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    /// Register a listener to be called when the given focus handle or one of its descendants loses focus.
    /// Returns a subscription and persists until the subscription is dropped.
    pub fn on_focus_out(
        &mut self,
        handle: &FocusHandle,
        cx: &mut App,
        mut listener: impl FnMut(FocusOutEvent, &mut Window, &mut App) + 'static,
    ) -> Subscription {
        let focus_id = handle.id;
        let (subscription, activate) =
            self.new_focus_listener(Box::new(move |event, window, cx| {
                if let Some(event) = event.focus_out(focus_id, cx) {
                    listener(event, window, cx)
                }
                true
            }));
        cx.defer(move |_| activate());
        subscription
    }

    pub(super) fn dispatch_focus_events(
        &mut self,
        previous_focus_path: SmallVec<[FocusId; 8]>,
        previous_window_active: bool,
        cx: &mut App,
    ) -> Option<FocusId> {
        let current_focus_path = self.rendered_frame.focus_path();
        let current_window_active = self.rendered_frame.window_active;
        let mut focus_before_listeners = self.focus;

        if previous_focus_path != current_focus_path
            || previous_window_active != current_window_active
        {
            if !previous_focus_path.is_empty() && current_focus_path.is_empty() {
                self.focus_lost_path = previous_focus_path.clone();
                self.focus_lost_listeners
                    .clone()
                    .retain(|listener| listener(self, cx));
                self.focus_lost_path = SmallVec::new();
                // The focus-lost fallback (e.g. a workspace refocusing itself) may target
                // an element that isn't part of the element tree, in which case scheduling
                // a redraw below would dispatch focus-lost again, looping forever. Only
                // track focus movement caused by the focus listeners.
                focus_before_listeners = self.focus;
            }

            let event = WindowFocusEvent {
                previous_focus_path: if previous_window_active {
                    previous_focus_path
                } else {
                    Default::default()
                },
                current_focus_path: if current_window_active {
                    current_focus_path
                } else {
                    Default::default()
                },
            };
            self.focus_listeners
                .clone()
                .retain(|listener| listener(&event, self, cx));
        }
        focus_before_listeners
    }
}
