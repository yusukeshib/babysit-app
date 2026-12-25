//! UIKit's own text selection on the text GPUI paints (iOS).
//!
//! Every selectable text of the window (a message, a reply, a code block)
//! is covered by a transparent view that answers `UITextInput` for it and
//! carries a read-only `UITextInteraction`: the long press, the double tap,
//! the loupe, the handles, the highlight and the edit menu are UIKit's. Only
//! the triple tap (a paragraph) is added here: read-only UIKit text has none.
//! GPUI still paints the text and still gets every touch the
//! gestures leave (taps on links, scrolling).
//!
//! The views answer from what the last frame painted ([`Doc`]), never by
//! calling into GPUI: UIKit asks at any time, also while GPUI is borrowed.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;

use gpui_kit::{Bounds, EntityId, Pixels, Point, Window, point, px, size};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyClass, AnyObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{
    NSArray, NSAttributedStringKey, NSComparisonResult, NSDictionary, NSRange, NSSet, NSString,
};
use objc2_ui_kit::*;
use raw_window_handle::{HasWindowHandle, RawWindowHandle};

use crate::text_document::{Doc, Painted, Run};

/// Half of Apple's 44 pt minimum touch target: how far from a selection's
/// end its handle still takes a drag.
const HANDLE_REACH: Pixels = px(22.);

/// How near the edge of its pane a finger that selects scrolls it, and the
/// most it scrolls in one step, at the edge.
const SCROLL_ZONE: f64 = 48.;
const SCROLL_STEP: f64 = 14.;
/// The time between two steps, in seconds.
const SCROLL_EVERY: f64 = 1. / 60.;

/// Scrolls the pane at a point (window coordinates) by a distance.
type Scroll = Rc<dyn Fn(Point<Pixels>, Pixels)>;

fn cg_point(at: Point<Pixels>) -> CGPoint {
    CGPoint::new(f64::from(f32::from(at.x)), f64::from(f32::from(at.y)))
}

fn cg_rect(bounds: Bounds<Pixels>) -> CGRect {
    CGRect::new(
        cg_point(bounds.origin),
        CGSize::new(
            f64::from(f32::from(bounds.size.width)),
            f64::from(f32::from(bounds.size.height)),
        ),
    )
}

fn from_cg(at: CGPoint) -> Point<Pixels> {
    point(px(at.x as f32), px(at.y as f32))
}

define_class!(
    #[unsafe(super = UITextPosition)]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppTextPosition"]
    #[ivars = usize]
    struct Position;
    unsafe impl NSObjectProtocol for Position {}
);

impl Position {
    fn at(offset: usize, mtm: MainThreadMarker) -> Retained<UITextPosition> {
        let this = Self::alloc(mtm).set_ivars(offset);
        // SAFETY: UITextPosition's designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.into_super()
    }
}

define_class!(
    #[unsafe(super = UITextRange)]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppTextRange"]
    #[ivars = Range<usize>]
    struct TextRange;
    unsafe impl NSObjectProtocol for TextRange {}
    impl TextRange {
        #[unsafe(method_id(start))]
        fn start(&self) -> Retained<UITextPosition> {
            Position::at(self.ivars().start, self.mtm())
        }
        #[unsafe(method_id(end))]
        fn end(&self) -> Retained<UITextPosition> {
            Position::at(self.ivars().end, self.mtm())
        }
        #[unsafe(method(isEmpty))]
        fn is_empty(&self) -> bool {
            self.ivars().is_empty()
        }
    }
);

impl TextRange {
    fn over(range: Range<usize>, mtm: MainThreadMarker) -> Retained<UITextRange> {
        let this = Self::alloc(mtm).set_ivars(range);
        // SAFETY: UITextRange's designated initializer.
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        this.into_super()
    }
}

struct SelectionRectIvars {
    rect: CGRect,
    first: bool,
    last: bool,
}

define_class!(
    #[unsafe(super = UITextSelectionRect)]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppTextSelectionRect"]
    #[ivars = SelectionRectIvars]
    struct SelectionRect;
    unsafe impl NSObjectProtocol for SelectionRect {}
    impl SelectionRect {
        #[unsafe(method(rect))]
        fn rect(&self) -> CGRect {
            self.ivars().rect
        }
        #[unsafe(method(containsStart))]
        fn contains_start(&self) -> bool {
            self.ivars().first
        }
        #[unsafe(method(containsEnd))]
        fn contains_end(&self) -> bool {
            self.ivars().last
        }
        #[unsafe(method(isVertical))]
        fn is_vertical(&self) -> bool {
            false
        }
        #[unsafe(method(writingDirection))]
        fn writing_direction(&self) -> NSWritingDirection {
            NSWritingDirection::Natural
        }
    }
);

define_class!(
    // Cuts a text's view (its highlight and handles) to where the text
    // shows; takes no touch itself.
    #[unsafe(super = UIView)]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppTextClipView"]
    struct ClipView;
    unsafe impl NSObjectProtocol for ClipView {}
    impl ClipView {
        #[unsafe(method_id(hitTest:withEvent:))]
        fn hit_test(&self, at: CGPoint, event: Option<&UIEvent>) -> Option<Retained<UIView>> {
            // SAFETY: UIView's own method with the arguments given.
            let hit: Option<Retained<UIView>> =
                unsafe { msg_send![super(self), hitTest: at, withEvent: event] };
            let hit =
                hit.filter(|hit| !std::ptr::eq(Retained::as_ptr(hit).cast::<Self>(), self));
            if let Some(text) = hit.as_deref().and_then(|hit| hit.downcast_ref::<SelectableView>())
            {
                text.make_selectable();
            }
            hit
        }
    }
);

struct TextIvars {
    /// The text's origin and runs in the last frame.
    painted: RefCell<(Point<Pixels>, Vec<Run>)>,
    /// `painted` as UIKit reads it, made when UIKit first asks: a frame
    /// (scrolling, a reply being written) must not pay for every text shown.
    doc: RefCell<Option<Rc<Doc>>>,
    selection: RefCell<Range<usize>>,
    delegate: RefCell<Weak<ProtocolObject<dyn UITextInputDelegate>>>,
    tokenizer: RefCell<Option<Retained<UITextInputStringTokenizer>>>,
    no_keyboard: Retained<UIView>,
    changed: Cell<bool>,
    /// The next `textMoved` shows the edit menu again.
    menu_due: Cell<bool>,
    /// `followFinger` runs again soon.
    following: Cell<bool>,
    /// The finger that selects scrolled the pane.
    scrolled: Cell<bool>,
    /// See [`SelectableView::make_selectable`].
    selectable: Cell<bool>,
    /// The edit menu after a triple tap; UIKit's gestures show their own.
    menu: OnceCell<Retained<UIEditMenuInteraction>>,
    triple_tapped: Cell<CGPoint>,
}

define_class!(
    #[unsafe(super = UIView)]
    #[thread_kind = MainThreadOnly]
    #[name = "BabysitAppSelectableTextView"]
    #[ivars = TextIvars]
    struct SelectableView;

    unsafe impl NSObjectProtocol for SelectableView {}

    impl SelectableView {
        #[unsafe(method(canBecomeFirstResponder))]
        fn can_become_first_responder(&self) -> bool {
            true
        }

        // The view answers UITextInput, for which UIKit would show the
        // keyboard: an empty one instead.
        #[unsafe(method_id(inputView))]
        fn input_view(&self) -> Option<Retained<UIView>> {
            Some(self.ivars().no_keyboard.clone())
        }

        // Another text or field took over: its selection is the only one.
        #[unsafe(method(resignFirstResponder))]
        fn resign_first_responder(&self) -> bool {
            // SAFETY: UIResponder's own method.
            let resigned: bool = unsafe { msg_send![super(self), resignFirstResponder] };
            if resigned {
                self.select(0..0);
            }
            resigned
        }

        #[unsafe(method(pointInside:withEvent:))]
        fn point_inside(&self, at: CGPoint, _event: Option<&UIEvent>) -> bool {
            let (at, doc) = (from_cg(at), self.doc());
            self.on_handle(at) || doc.rects(0..doc.len).iter().any(|r| r.contains(&at))
        }

        // The touches the gestures leave are GPUI's.
        #[unsafe(method(touchesBegan:withEvent:))]
        fn touches_began(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if let Some(view) = self.gpui_view() {
                view.touchesBegan_withEvent(touches, event);
            }
        }
        #[unsafe(method(touchesMoved:withEvent:))]
        fn touches_moved(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if let Some(view) = self.gpui_view() {
                view.touchesMoved_withEvent(touches, event);
            }
        }
        #[unsafe(method(touchesEnded:withEvent:))]
        fn touches_ended(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if let Some(view) = self.gpui_view() {
                view.touchesEnded_withEvent(touches, event);
            }
        }
        #[unsafe(method(touchesCancelled:withEvent:))]
        fn touches_cancelled(&self, touches: &NSSet<UITouch>, event: Option<&UIEvent>) {
            if let Some(view) = self.gpui_view() {
                view.touchesCancelled_withEvent(touches, event);
            }
        }

        // Without a selection there is no menu item to show, so no menu.
        #[unsafe(method(canPerformAction:withSender:))]
        fn can_perform_action(&self, action: Sel, sender: Option<&AnyObject>) -> bool {
            let selection = self.ivars().selection.borrow().clone();
            if selection.is_empty() {
                false
            } else if action == sel!(copy:) {
                true
            } else if action == sel!(selectAll:) {
                selection != (0..self.doc().len)
            } else if [sel!(cut:), sel!(paste:), sel!(delete:)].contains(&action) {
                false
            } else {
                // Look Up, Translate, Share…
                // SAFETY: UIResponder's own method with the arguments given.
                unsafe { msg_send![super(self), canPerformAction: action, withSender: sender] }
            }
        }

        #[unsafe(method(copy:))]
        fn copy_action(&self, _sender: Option<&AnyObject>) {
            let text = self.doc().slice(self.ivars().selection.borrow().clone());
            // SAFETY: the pasteboard is written on the main thread.
            unsafe { UIPasteboard::generalPasteboard().setString(Some(&NSString::from_str(&text))) };
        }

        #[unsafe(method(selectAll:))]
        fn select_all_action(&self, _sender: Option<&AnyObject>) {
            self.select(0..self.doc().len);
            // The menu that ran this one closes first.
            // SAFETY: `menuAgain` takes no argument; UIKit retains the view
            // until it ran.
            unsafe {
                let _: () = msg_send![
                    self,
                    performSelector: sel!(menuAgain),
                    withObject: Option::<&AnyObject>::None,
                    afterDelay: 0f64
                ];
            }
        }

        #[unsafe(method(menuAgain))]
        fn menu_again(&self) {
            self.reopen_menu();
        }

        // The third tap is also a single tap to UIKit's own gestures, which
        // change the selection: the paragraph is selected after them.
        #[unsafe(method(tripleTapped:))]
        fn triple_tapped(&self, recognizer: &UITapGestureRecognizer) {
            self.ivars().triple_tapped.set(recognizer.locationInView(Some(self)));
            // SAFETY: `selectParagraph` takes no argument; UIKit retains the
            // view until it ran.
            unsafe {
                let _: () = msg_send![
                    self,
                    performSelector: sel!(selectParagraph),
                    withObject: Option::<&AnyObject>::None,
                    afterDelay: 0f64
                ];
            }
        }

        #[unsafe(method(selectParagraph))]
        fn select_paragraph(&self) {
            let at = self.ivars().triple_tapped.get();
            let doc = self.doc();
            let range = doc.paragraph(doc.character_at(from_cg(at)));
            if range.is_empty() || !self.becomeFirstResponder() {
                return;
            }
            // UIKit's own gestures show the highlight and the handles; no
            // such gesture ran.
            for interaction in self.interactions().iter() {
                if let Some(display) = AsRef::<AnyObject>::as_ref(&*interaction)
                    .downcast_ref::<UITextSelectionDisplayInteraction>()
                {
                    display.setActivated(true);
                }
            }
            self.select(range);
            self.show_menu(from_cg(at));
        }

        // While a finger selects: near the pane's edge the pane scrolls and
        // the selection goes on, also when the finger rests there.
        #[unsafe(method(followFinger))]
        fn follow_finger(&self) {
            self.ivars().following.set(false);
            let (Some(gesture), Some(root), Some(pane)) =
                (self.selecting(), self.gpui_view(), self.pane())
            else {
                // The scrolling closed the menu UIKit shows at the end.
                if self.ivars().scrolled.take() {
                    self.reopen_menu();
                }
                return;
            };
            self.follow_soon();
            let at = gesture.locationInView(Some(&root));
            let into = |distance: f64| (1. - distance / SCROLL_ZONE).clamp(0., 1.);
            let top = f64::from(f32::from(pane.top()));
            let bottom = f64::from(f32::from(pane.bottom()));
            let step = (into(bottom - at.y) - into(at.y - top)) * SCROLL_STEP;
            if step == 0. {
                return;
            }
            let selection = self.ivars().selection.borrow().clone();
            let reached = self.doc().offset_at(from_cg(gesture.locationInView(Some(self))));
            if step > 0. && reached > selection.end {
                self.select(selection.start..reached);
            } else if step < 0. && reached < selection.start {
                self.select(reached..selection.end);
            }
            self.ivars().scrolled.set(true);
            let scroll = SCROLL.with_borrow(Clone::clone);
            if let Some(scroll) = scroll {
                scroll(from_cg(at), px(step as f32));
            }
        }

        // Runs after the frame that moved or changed the text, outside
        // GPUI's borrows: UIKit places the highlight and handles again.
        #[unsafe(method(textMoved))]
        fn text_moved(&self) {
            self.ivars().changed.set(false);
            self.tell_selection_changed(|| {});
            if self.ivars().menu_due.take() {
                self.reopen_menu();
            }
        }
    }

    unsafe impl UIEditMenuInteractionDelegate for SelectableView {
        // The menu goes beside the selection, not over it.
        #[unsafe(method(editMenuInteraction:targetRectForConfiguration:))]
        fn menu_target(
            &self,
            _menu: &UIEditMenuInteraction,
            _place: &UIEditMenuConfiguration,
        ) -> CGRect {
            let rects = self.doc().rects(self.ivars().selection.borrow().clone());
            let seen = self.visible();
            rects
                .into_iter()
                .filter(|r| r.intersects(&seen))
                .reduce(|all, r| all.union(&r))
                .map_or(CGRect::ZERO, cg_rect)
        }
    }

    unsafe impl UIKeyInput for SelectableView {
        #[unsafe(method(hasText))]
        fn has_text(&self) -> bool {
            self.doc().len > 0
        }
        #[unsafe(method(insertText:))]
        fn insert_text(&self, _text: &NSString) {}
        #[unsafe(method(deleteBackward))]
        fn delete_backward(&self) {}
    }

    unsafe impl UITextInputTraits for SelectableView {}

    unsafe impl UITextInput for SelectableView {
        #[unsafe(method_id(textInRange:))]
        fn text_in_range(&self, range: Option<&UITextRange>) -> Option<Retained<NSString>> {
            (|| {
                let range = self.range_of(range?)?;
                Some(NSString::from_str(&self.doc().slice(range)))
            })()
        }
        #[unsafe(method(replaceRange:withText:))]
        fn replace_range(&self, _range: &UITextRange, _text: &NSString) {}
        #[unsafe(method_id(selectedTextRange))]
        fn selected_text_range(&self) -> Option<Retained<UITextRange>> {
            // An empty one would be a caret, which a long press near it moves
            // instead of selecting the word there.
            let range = self.ivars().selection.borrow().clone();
            (!range.is_empty()).then(|| TextRange::over(range, self.mtm()))
        }
        // UIKit's own change: it needs no word of it.
        #[unsafe(method(setSelectedTextRange:))]
        fn set_selected_text_range(&self, range: Option<&UITextRange>) {
            let range = range.and_then(|r| self.range_of(r)).unwrap_or(0..0);
            *self.ivars().selection.borrow_mut() = range;
        }
        #[unsafe(method_id(markedTextRange))]
        fn marked_text_range(&self) -> Option<Retained<UITextRange>> {
            None
        }
        #[unsafe(method_id(markedTextStyle))]
        fn marked_text_style(
            &self,
        ) -> Option<Retained<NSDictionary<NSAttributedStringKey, AnyObject>>> {
            None
        }
        #[unsafe(method(setMarkedTextStyle:))]
        unsafe fn set_marked_text_style(
            &self,
            _style: Option<&NSDictionary<NSAttributedStringKey, AnyObject>>,
        ) {
        }
        #[unsafe(method(setMarkedText:selectedRange:))]
        fn set_marked_text(&self, _text: Option<&NSString>, _selection: NSRange) {}
        #[unsafe(method(unmarkText))]
        fn unmark_text(&self) {}
        #[unsafe(method_id(beginningOfDocument))]
        fn beginning_of_document(&self) -> Retained<UITextPosition> {
            Position::at(0, self.mtm())
        }
        #[unsafe(method_id(endOfDocument))]
        fn end_of_document(&self) -> Retained<UITextPosition> {
            Position::at(self.doc().len, self.mtm())
        }
        #[unsafe(method_id(textRangeFromPosition:toPosition:))]
        fn text_range(
            &self,
            from: &UITextPosition,
            to: &UITextPosition,
        ) -> Option<Retained<UITextRange>> {
            (|| {
                let (a, b) = (self.offset_of(from)?, self.offset_of(to)?);
                Some(TextRange::over(a.min(b)..a.max(b), self.mtm()))
            })()
        }
        #[unsafe(method_id(positionFromPosition:offset:))]
        fn position_offset(
            &self,
            from: &UITextPosition,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            (|| {
                let to = self.offset_of(from)?.checked_add_signed(offset)?;
                (to <= self.doc().len).then(|| Position::at(to, self.mtm()))
            })()
        }
        #[unsafe(method_id(positionFromPosition:inDirection:offset:))]
        fn position_direction(
            &self,
            from: &UITextPosition,
            direction: UITextLayoutDirection,
            offset: isize,
        ) -> Option<Retained<UITextPosition>> {
            (|| {
                match direction {
                    UITextLayoutDirection::Left => {
                        self.positionFromPosition_offset(from, offset.checked_neg()?)
                    }
                    UITextLayoutDirection::Right => self.positionFromPosition_offset(from, offset),
                    _ => {
                        let doc = self.doc();
                        let caret = doc.caret(self.offset_of(from)?)?;
                        let sign = if direction == UITextLayoutDirection::Up { -1. } else { 1. };
                        let to = doc.offset_at(point(
                            caret.origin.x,
                            caret.origin.y + caret.size.height * (0.5 + sign * offset as f32),
                        ));
                        Some(Position::at(to, self.mtm()))
                    }
                }
            })()
        }
        #[unsafe(method(comparePosition:toPosition:))]
        fn compare_position(
            &self,
            position: &UITextPosition,
            other: &UITextPosition,
        ) -> NSComparisonResult {
            match self.offset_of(position).cmp(&self.offset_of(other)) {
                std::cmp::Ordering::Less => NSComparisonResult::Ascending,
                std::cmp::Ordering::Equal => NSComparisonResult::Same,
                std::cmp::Ordering::Greater => NSComparisonResult::Descending,
            }
        }
        #[unsafe(method(offsetFromPosition:toPosition:))]
        fn offset_from_position(&self, from: &UITextPosition, to: &UITextPosition) -> isize {
            match (self.offset_of(from), self.offset_of(to)) {
                (Some(a), Some(b)) => b as isize - a as isize,
                _ => 0,
            }
        }
        #[unsafe(method_id(inputDelegate))]
        fn input_delegate(&self) -> Option<Retained<ProtocolObject<dyn UITextInputDelegate>>> {
            self.ivars().delegate.borrow().load()
        }
        #[unsafe(method(setInputDelegate:))]
        fn set_input_delegate(&self, delegate: Option<&ProtocolObject<dyn UITextInputDelegate>>) {
            *self.ivars().delegate.borrow_mut() = delegate.map(Weak::new).unwrap_or_default();
        }
        #[unsafe(method_id(tokenizer))]
        fn input_tokenizer(&self) -> Retained<ProtocolObject<dyn UITextInputTokenizer>> {
            let made = self.ivars().tokenizer.borrow().clone();
            let tokenizer = made.unwrap_or_else(|| {
                // SAFETY: this view implements UITextInput; the tokenizer
                // does not retain it.
                let new = unsafe {
                    UITextInputStringTokenizer::initWithTextInput(
                        UITextInputStringTokenizer::alloc(self.mtm()),
                        self,
                    )
                };
                *self.ivars().tokenizer.borrow_mut() = Some(new.clone());
                new
            });
            ProtocolObject::from_retained(tokenizer)
        }
        #[unsafe(method_id(positionWithinRange:farthestInDirection:))]
        fn farthest_position(
            &self,
            range: &UITextRange,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextPosition>> {
            (|| {
                let range = self.range_of(range)?;
                let back = matches!(
                    direction,
                    UITextLayoutDirection::Left | UITextLayoutDirection::Up
                );
                Some(Position::at(if back { range.start } else { range.end }, self.mtm()))
            })()
        }
        #[unsafe(method_id(characterRangeByExtendingPosition:inDirection:))]
        fn extending_range(
            &self,
            position: &UITextPosition,
            direction: UITextLayoutDirection,
        ) -> Option<Retained<UITextRange>> {
            (|| {
                let offset = self.offset_of(position)?;
                let back = matches!(
                    direction,
                    UITextLayoutDirection::Left | UITextLayoutDirection::Up
                );
                self.character(if back { offset.checked_sub(1)? } else { offset })
            })()
        }
        #[unsafe(method(baseWritingDirectionForPosition:inDirection:))]
        fn base_writing_direction(
            &self,
            _position: &UITextPosition,
            _direction: UITextStorageDirection,
        ) -> NSWritingDirection {
            NSWritingDirection::Natural
        }
        #[unsafe(method(setBaseWritingDirection:forRange:))]
        fn set_base_writing_direction(&self, _direction: NSWritingDirection, _range: &UITextRange) {}
        #[unsafe(method(firstRectForRange:))]
        fn first_rect(&self, range: &UITextRange) -> CGRect {
            self.range_of(range)
                .and_then(|r| self.doc().rects(r).first().copied())
                .map_or(CGRect::ZERO, cg_rect)
        }
        #[unsafe(method(caretRectForPosition:))]
        fn caret_rect(&self, position: &UITextPosition) -> CGRect {
            self.offset_of(position)
                .and_then(|o| self.doc().caret(o))
                .map_or(CGRect::ZERO, cg_rect)
        }
        #[unsafe(method_id(selectionRectsForRange:))]
        fn selection_rects(&self, range: &UITextRange) -> Retained<NSArray<UITextSelectionRect>> {
            let rects = self.range_of(range).map_or(Vec::new(), |r| self.doc().rects(r));
            let count = rects.len();
            let rects: Vec<_> = rects
                .into_iter()
                .enumerate()
                .map(|(ix, rect)| {
                    let this = SelectionRect::alloc(self.mtm()).set_ivars(SelectionRectIvars {
                        rect: cg_rect(rect),
                        first: ix == 0,
                        last: ix + 1 == count,
                    });
                    // SAFETY: UITextSelectionRect's designated initializer.
                    let this: Retained<SelectionRect> = unsafe { msg_send![super(this), init] };
                    this.into_super()
                })
                .collect();
            NSArray::from_retained_slice(&rects)
        }
        #[unsafe(method_id(closestPositionToPoint:))]
        fn closest_position(&self, at: CGPoint) -> Option<Retained<UITextPosition>> {
            // UIKit asks at each move of a finger that selects; it tells the
            // selection only at the end.
            if self.selecting().is_some() {
                self.follow_soon();
            }
            Some(Position::at(self.doc().offset_at(from_cg(at)), self.mtm()))
        }
        #[unsafe(method_id(closestPositionToPoint:withinRange:))]
        fn closest_position_within_range(
            &self,
            at: CGPoint,
            range: &UITextRange,
        ) -> Option<Retained<UITextPosition>> {
            (|| {
                let range = self.range_of(range)?;
                let offset = self.doc().offset_at(from_cg(at)).clamp(range.start, range.end);
                Some(Position::at(offset, self.mtm()))
            })()
        }
        #[unsafe(method_id(characterRangeAtPoint:))]
        fn character_range_at_point(&self, at: CGPoint) -> Option<Retained<UITextRange>> {
            self.character(self.doc().character_at(from_cg(at)))
        }
        #[unsafe(method_id(textInputView))]
        fn text_input_view(&self) -> Retained<UIView> {
            self.retain().into_super()
        }
    }
);

impl SelectableView {
    fn new(origin: Point<Pixels>, runs: Vec<Run>, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(TextIvars {
            painted: RefCell::new((origin, runs)),
            doc: RefCell::new(None),
            selection: RefCell::new(0..0),
            delegate: RefCell::new(Weak::default()),
            tokenizer: RefCell::new(None),
            no_keyboard: UIView::new(mtm),
            changed: Cell::new(false),
            menu_due: Cell::new(false),
            following: Cell::new(false),
            scrolled: Cell::new(false),
            selectable: Cell::new(false),
            menu: OnceCell::new(),
            triple_tapped: Cell::new(CGPoint::ZERO),
        });
        // SAFETY: UIView's designated initializer.
        unsafe { msg_send![super(this), initWithFrame: CGRect::ZERO] }
    }

    /// Adds UIKit's selection to the text, at the first touch on it: the
    /// touch reaches the gestures added while UIKit looks for its view. Of
    /// all the work for a text shown this costs by far the most, and most
    /// texts scroll by untouched.
    fn make_selectable(&self) {
        if self.ivars().selectable.replace(true) {
            return;
        }
        let mtm = self.mtm();
        let interaction =
            UITextInteraction::textInteractionForMode(UITextInteractionMode::NonEditable, mtm);
        // SAFETY: the view implements UITextInput, which `textInput` needs.
        unsafe { interaction.setTextInput(Some(self)) };
        self.addInteraction(ProtocolObject::from_ref(&*interaction));
        // iOS 16 has no way to show a selection its own gestures did not
        // make: it goes without the triple tap.
        if AnyClass::get(c"UITextSelectionDisplayInteraction").is_some() {
            // SAFETY: the view answers `tripleTapped:`; the recognizer it
            // owns does not retain it.
            let triple = unsafe {
                UITapGestureRecognizer::initWithTarget_action(
                    UITapGestureRecognizer::alloc(mtm),
                    Some(self),
                    Some(sel!(tripleTapped:)),
                )
            };
            triple.setNumberOfTapsRequired(3);
            self.addGestureRecognizer(&triple);
        }
        self.pass_taps();
    }

    /// The document now: held by the caller, so UIKit asking again in the
    /// middle finds nothing borrowed.
    fn doc(&self) -> Rc<Doc> {
        let made = self.ivars().doc.borrow().clone();
        made.unwrap_or_else(|| {
            let (origin, runs) = self.ivars().painted.borrow().clone();
            let doc = Rc::new(Doc::new(origin, runs));
            *self.ivars().doc.borrow_mut() = Some(doc.clone());
            doc
        })
    }

    fn offset_of(&self, position: &UITextPosition) -> Option<usize> {
        let offset = *position.downcast_ref::<Position>()?.ivars();
        // One from before the text got shorter.
        Some(offset.min(self.doc().len))
    }

    fn range_of(&self, range: &UITextRange) -> Option<Range<usize>> {
        let range = range.downcast_ref::<TextRange>()?.ivars().clone();
        let len = self.doc().len;
        Some(range.start.min(len)..range.end.min(len))
    }

    /// Whether `at` (in the view) takes hold of a handle of the selection.
    fn on_handle(&self, at: Point<Pixels>) -> bool {
        let selection = self.ivars().selection.borrow().clone();
        if selection.is_empty() {
            return false;
        }
        let rects = self.doc().rects(selection);
        let (Some(first), Some(last)) = (rects.first(), rects.last()) else {
            return false;
        };
        let start = Bounds::from_corners(first.origin, first.bottom_left());
        let end = Bounds::from_corners(last.top_right(), last.bottom_right());
        [start, end]
            .iter()
            .any(|handle| handle.dilate(HANDLE_REACH).contains(&at))
    }

    /// The whole character (an emoji, a surrogate pair) at `offset`.
    fn character(&self, offset: usize) -> Option<Retained<UITextRange>> {
        let doc = self.doc();
        if offset >= doc.len {
            return None;
        }
        let range = NSString::from_str(&doc.text).rangeOfComposedCharacterSequenceAtIndex(offset);
        Some(TextRange::over(
            range.location..range.location + range.length,
            self.mtm(),
        ))
    }

    /// Shows the edit menu for a selection UIKit's gestures did not make.
    fn show_menu(&self, at: Point<Pixels>) {
        let at = cg_point(at);
        let menu = self.ivars().menu.get_or_init(|| {
            let menu = UIEditMenuInteraction::initWithDelegate(
                UIEditMenuInteraction::alloc(self.mtm()),
                Some(ProtocolObject::from_ref(self)),
            );
            self.addInteraction(ProtocolObject::from_ref(&*menu));
            menu
        });
        // SAFETY: no identifier.
        let place = unsafe {
            UIEditMenuConfiguration::configurationWithIdentifier_sourcePoint(None, at, self.mtm())
        };
        menu.presentEditMenuWithConfiguration(&place);
    }

    /// Shows the edit menu for the selection as it is.
    fn reopen_menu(&self) {
        self.show_menu(self.visible().center());
    }

    /// The part of the text that shows.
    fn visible(&self) -> Bounds<Pixels> {
        let Some(clip) = self.superview() else {
            return Bounds::default();
        };
        let seen = self.convertRect_fromView(clip.bounds(), Some(&clip));
        Bounds::new(
            from_cg(seen.origin),
            size(px(seen.size.width as f32), px(seen.size.height as f32)),
        )
    }

    /// Leaves taps to GPUI too: UIKit's tap gestures would take the touch
    /// (or hold back its end), and a link would not open.
    fn pass_taps(&self) {
        for gesture in self.gestureRecognizers().iter().flatten() {
            gesture.setDelaysTouchesEnded(false);
            if gesture.downcast_ref::<UITapGestureRecognizer>().is_some() {
                gesture.setCancelsTouchesInView(false);
            }
        }
    }

    /// The gesture a finger is selecting with (UIKit's long press or a
    /// handle).
    fn selecting(&self) -> Option<Retained<UIGestureRecognizer>> {
        if !self.isFirstResponder() {
            return None;
        }
        self.gestureRecognizers()?.iter().find(|g| {
            matches!(
                g.state(),
                UIGestureRecognizerState::Began | UIGestureRecognizerState::Changed
            )
        })
    }

    /// Runs `followFinger` soon, unless it already will.
    fn follow_soon(&self) {
        if self.ivars().following.replace(true) {
            return;
        }
        // SAFETY: `followFinger` takes no argument; UIKit retains the view
        // until it ran.
        unsafe {
            let _: () = msg_send![
                self,
                performSelector: sel!(followFinger),
                withObject: Option::<&AnyObject>::None,
                afterDelay: SCROLL_EVERY
            ];
        }
    }

    /// The pane the text scrolls in.
    fn pane(&self) -> Option<Bounds<Pixels>> {
        SHOWN.with_borrow(|shown| {
            shown
                .values()
                .find(|s| std::ptr::eq(Retained::as_ptr(&s.view), self))
                .map(|s| s.pane)
        })
    }

    fn gpui_view(&self) -> Option<Retained<UIView>> {
        self.superview()?.superview()
    }

    fn tell_selection_changed(&self, change: impl FnOnce()) {
        let delegate = self.ivars().delegate.borrow().load();
        let input = Some(ProtocolObject::from_ref(self));
        if let Some(delegate) = &delegate {
            delegate.selectionWillChange(input);
        }
        change();
        if let Some(delegate) = &delegate {
            delegate.selectionDidChange(input);
        }
    }

    fn select(&self, range: Range<usize>) {
        self.tell_selection_changed(|| *self.ivars().selection.borrow_mut() = range);
    }

    /// Takes the text as painted now. A selection stays while the text up
    /// to its end is the same (a reply that is still written grows). UIKit
    /// hears only of a change of the selected text's place: it closes the
    /// edit menu each time.
    fn update(&self, origin: Point<Pixels>, runs: Vec<Run>, moved: bool) {
        let selection = self.ivars().selection.borrow().clone();
        // Only the selected text compares its old and new contents.
        let old = (!selection.is_empty()).then(|| self.doc());
        *self.ivars().painted.borrow_mut() = (origin, runs);
        *self.ivars().doc.borrow_mut() = None;
        let Some(old) = old else {
            return;
        };
        let doc = self.doc();
        let kept =
            selection.end <= doc.len && old.slice(0..selection.end) == doc.slice(0..selection.end);
        if !kept {
            *self.ivars().selection.borrow_mut() = 0..0;
        }
        let stays = kept && !moved && old.rects(selection.clone()) == doc.rects(selection);
        if !stays && !self.ivars().changed.replace(true) {
            // SAFETY: `textMoved` takes no argument; UIKit retains the
            // view until it ran.
            unsafe {
                let _: () = msg_send![
                    self,
                    performSelector: sel!(textMoved),
                    withObject: Option::<&AnyObject>::None,
                    afterDelay: 0f64
                ];
            }
        }
    }
}

struct Shown {
    clip: Retained<ClipView>,
    view: Retained<SelectableView>,
    bounds: Bounds<Pixels>,
    pane: Bounds<Pixels>,
}

thread_local! {
    /// See [`on_scroll`].
    static SCROLL: RefCell<Option<Scroll>> = const { RefCell::new(None) };
    /// The views on the texts of the last frame (the app has one window).
    static SHOWN: RefCell<HashMap<EntityId, Shown>> = RefCell::new(HashMap::new());
    /// The inset of the last frame; see [`steady_bottom`].
    static BOTTOM: Cell<Pixels> = const { Cell::new(px(0.)) };
}

/// Puts the views on the texts the frame painted, in paint order; the ones
/// whose text is gone go with their selection.
pub fn sync(window: &Window, texts: Vec<Painted>) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let root = match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
        Ok(RawWindowHandle::UiKit(h)) => h.ui_view,
        _ => return,
    };
    // SAFETY: GPUI's iOS window hands out its live UIView.
    let root: &UIView = unsafe { root.cast::<UIView>().as_ref() };
    let mut before = SHOWN.take();
    let mut now = HashMap::new();
    for text in texts {
        let clip = text.clip.intersect(&text.bounds);
        if text.runs.is_empty() || clip.size.width <= px(0.) || clip.size.height <= px(0.) {
            continue;
        }
        let shown = match before.remove(&text.id) {
            Some(mut shown) => {
                let moved = shown.bounds.origin != text.bounds.origin;
                shown.bounds = text.bounds;
                shown.pane = text.clip;
                shown.view.update(text.bounds.origin, text.runs, moved);
                shown
            }
            None => {
                // SAFETY: UIView's designated initializer.
                let clip: Retained<ClipView> =
                    unsafe { msg_send![ClipView::alloc(mtm), initWithFrame: CGRect::ZERO] };
                clip.setClipsToBounds(true);
                let view = SelectableView::new(text.bounds.origin, text.runs, mtm);
                clip.addSubview(&view);
                root.addSubview(&clip);
                Shown {
                    clip,
                    view,
                    bounds: text.bounds,
                    pane: text.clip,
                }
            }
        };
        // Room beside the text for the handles' knobs, inside the pane.
        let room = text.bounds.dilate(HANDLE_REACH).intersect(&text.clip);
        shown.clip.setFrame(cg_rect(room));
        shown.view.setFrame(cg_rect(Bounds::new(
            text.bounds.origin - room.origin,
            text.bounds.size,
        )));
        now.insert(text.id, shown);
    }
    SHOWN.set(now);
    for gone in before.into_values() {
        gone.clip.removeFromSuperview();
    }
}

/// `scroll` is called, outside GPUI's borrows, while a finger that selects
/// is near the edge of the pane.
pub fn on_scroll(scroll: Scroll) {
    SCROLL.set(Some(scroll));
}

/// Whether text is selected in one of the texts shown.
pub fn has_selection() -> bool {
    SHOWN.with_borrow(|shown| {
        shown
            .values()
            .any(|s| s.view.isFirstResponder() && !s.view.ivars().selection.borrow().is_empty())
    })
}

/// The inset at the window's bottom to lay out for, `bottom` now. A long
/// press on a text closes the keyboard; the text would move away under the
/// finger, which then selects up to where it is. So the room the keyboard
/// leaves is used only once the finger is up.
pub fn steady_bottom(bottom: Pixels, window: &mut Window) -> Pixels {
    let before = BOTTOM.replace(bottom);
    if before <= bottom {
        return bottom;
    }
    let selected = SHOWN.with_borrow(|shown| {
        shown
            .values()
            .find(|s| s.view.isFirstResponder())
            .map(|s| s.view.clone())
    });
    if let Some(view) = selected {
        if view.selecting().is_some() {
            BOTTOM.set(before);
            // UIKit does not say when its gesture ends.
            window.request_animation_frame();
            return before;
        }
        view.ivars().menu_due.set(true);
    }
    bottom
}

/// A tap at `at` (window coordinates): one outside the selected text and its
/// handles, which reach out of it, ends its selection, as in the system's
/// text views.
pub fn tapped(at: Point<Pixels>) {
    let selected = SHOWN.with_borrow(|shown| {
        shown
            .values()
            .find(|s| {
                s.view.isFirstResponder()
                    && !s.bounds.contains(&at)
                    && !s.view.on_handle(at - s.bounds.origin)
            })
            .map(|s| s.view.clone())
    });
    if let Some(view) = selected {
        view.resignFirstResponder();
    }
}
