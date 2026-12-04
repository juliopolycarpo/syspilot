//! What screen readers get from the drawn window: UI Automation elements
//! for the headline, the steps, the reason, the bar, the footer and the
//! buttons, and an announcement when the update moves on or stops.
//!
//! The task dialog gave this for free. Here a provider answers from the
//! window's [`View`], which the window keeps up to date; the providers
//! ask to be called on the window's own thread, so they never race it.

use std::cell::RefCell;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::sync::Arc;

use syspilot_text::{Language, companion as text};
use windows::Win32::Foundation::{E_INVALIDARG, E_OUTOFMEMORY, HWND, LPARAM, POINT, WPARAM};
use windows::Win32::System::Com::SAFEARRAY;
use windows::Win32::System::Ole::{SafeArrayCreateVector, SafeArrayDestroy, SafeArrayPutElement};
use windows::Win32::System::Variant::{VARIANT, VT_I4};
use windows::Win32::UI::Accessibility::{
    HeadingLevel1, IInvokeProvider, IInvokeProvider_Impl, IRangeValueProvider,
    IRangeValueProvider_Impl, IRawElementProviderFragment, IRawElementProviderFragment_Impl,
    IRawElementProviderFragmentRoot, IRawElementProviderFragmentRoot_Impl,
    IRawElementProviderSimple, IRawElementProviderSimple_Impl, NavigateDirection,
    NavigateDirection_FirstChild, NavigateDirection_LastChild, NavigateDirection_NextSibling,
    NavigateDirection_Parent, NavigateDirection_PreviousSibling, NotificationKind_ActionCompleted,
    NotificationProcessing_ImportantMostRecent, ProviderOptions,
    ProviderOptions_ServerSideProvider, ProviderOptions_UseComThreading,
    StructureChangeType_ChildrenInvalidated, UIA_AutomationFocusChangedEventId,
    UIA_AutomationIdPropertyId, UIA_ButtonControlTypeId, UIA_ControlTypePropertyId,
    UIA_HasKeyboardFocusPropertyId, UIA_HeadingLevelPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsKeyboardFocusablePropertyId, UIA_NamePropertyId, UIA_PATTERN_ID,
    UIA_PROPERTY_ID, UIA_ProgressBarControlTypeId, UIA_RangeValuePatternId,
    UIA_RangeValueValuePropertyId, UIA_TextControlTypeId, UiaAppendRuntimeId,
    UiaClientsAreListening, UiaDisconnectProvider, UiaHostProviderFromHwnd,
    UiaRaiseAutomationEvent, UiaRaiseAutomationPropertyChangedEvent, UiaRaiseNotificationEvent,
    UiaRaiseStructureChangedEvent, UiaRect, UiaReturnRawElementProvider,
};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};
use windows::core::{BOOL, BSTR, Error, IUnknown, Interface, Result, implement};

use crate::layout::{Layout, Rect};
use crate::progress::BAR_END;
use crate::screen::{Bar, Command, Mark, Screen};
use crate::win32::{WindowHandle, dpi_of};

/// What the window posts itself when a screen reader presses a button;
/// `wparam` is the button's index.
pub const INVOKE_MESSAGE: u32 = WM_APP + 1;

/// What is on show, for the providers.
pub struct View {
    /// The window.
    pub window: HWND,
    /// What it shows.
    pub screen: Screen,
    /// Where.
    pub layout: Layout,
    /// The button the keyboard is on.
    pub focus: Option<usize>,
    /// Active UI language for screen-reader labels.
    pub language: Language,
}

/// The view and the one root element, shared by the window and every
/// provider it handed out.
#[derive(Default)]
pub struct Shared {
    view: RefCell<Option<View>>,
    root: RefCell<Option<IRawElementProviderSimple>>,
    /// The threads the providers read the view on, which a test compares
    /// with the window's.
    #[cfg(test)]
    read_on: std::sync::Mutex<Vec<std::thread::ThreadId>>,
}

// SAFETY: the `RefCell`s and the interface pointer inside are only touched on
// the window's thread. That holds only while the providers (see `Element`)
// are not agile (`Agile = false`: no `IAgileObject`, no free-threaded
// `IMarshal`), ask UI Automation for `UseComThreading` and live in a
// single-threaded apartment: then COM calls into them on that thread and
// nowhere else. The window's own handle, `Access`, is `!Send` (checked below),
// so safe code can't move a `Shared` to another thread either. The toolkit
// that makes COM objects requires `Send + Sync` of their state, which this is
// not by type.
unsafe impl Send for Shared {}

// SAFETY: as for `Send` above: no second thread ever holds a reference.
unsafe impl Sync for Shared {}

/// A part of the window a screen reader can land on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Part {
    /// The window itself.
    Root,
    /// The headline.
    Headline,
    /// A step.
    Row(usize),
    /// The reason for a failure.
    Reason,
    /// The bar.
    Bar,
    /// The footer.
    Note,
    /// A button.
    Button(usize),
}

/// The parts on show, in reading order.
pub fn parts(screen: &Screen) -> Vec<Part> {
    let mut parts = vec![Part::Headline];
    parts.extend((0..screen.rows.len()).map(Part::Row));
    parts.extend(screen.reason.as_ref().map(|_| Part::Reason));
    parts.extend(screen.bar.map(|_| Part::Bar));
    parts.extend(screen.note.map(|_| Part::Note));
    parts.extend((0..screen.buttons.len()).map(Part::Button));
    parts
}

/// Where `part` is drawn.
fn rect_of(layout: &Layout, part: Part) -> Option<Rect> {
    match part {
        Part::Root => None,
        Part::Headline => Some(layout.headline),
        Part::Row(index) => layout.rows.get(index).map(|&(mark, text)| Rect {
            width: text.right() - mark.x,
            x: mark.x,
            ..text
        }),
        Part::Reason => layout.reason,
        Part::Bar => layout.bar,
        Part::Note => layout.note,
        Part::Button(index) => layout.buttons.get(index).copied(),
    }
}

/// The part at `(x, y)`, in the window's content.
fn part_at(screen: &Screen, layout: &Layout, x: f32, y: f32) -> Option<Part> {
    parts(screen)
        .into_iter()
        .find(|&part| rect_of(layout, part).is_some_and(|rect| rect.contains(x, y)))
}

/// What a screen reader reads for `part`.
pub fn name(screen: &Screen, part: Part, language: Language) -> String {
    match part {
        Part::Root => String::new(),
        Part::Headline => screen.headline.clone(),
        Part::Row(index) => screen.rows.get(index).map_or_else(String::new, |row| {
            let state = match row.mark {
                Mark::Done => text::mark_done(language),
                Mark::Current => text::mark_current(language),
                Mark::Pending => text::mark_pending(language),
                Mark::Failed => text::mark_failed(language),
            };
            format!("{}, {state}", row.text)
        }),
        Part::Reason => screen.reason.clone().unwrap_or_default(),
        Part::Bar => text::progress_bar_name(language).to_owned(),
        Part::Note => screen.note.unwrap_or_default().to_owned(),
        Part::Button(index) => {
            screen.buttons.get(index).map_or_else(String::new, |button| button.label.to_owned())
        }
    }
}

/// What a screen reader is told when `after` replaces `before`: how the
/// update ended, or the step it moved on to.
pub fn announcement(before: Option<&Screen>, after: &Screen) -> Option<String> {
    if let Some(reason) = &after.reason {
        let new = before.is_none_or(|before| before.reason.as_ref() != Some(reason));
        return new.then(|| format!("{}. {reason}", after.headline));
    }
    let step = after.current().map(|row| row.text);
    match before {
        None => Some(match step {
            Some(step) => format!("{}. {step}", after.headline),
            None => after.headline.clone(),
        }),
        Some(before) if before.headline != after.headline => Some(after.headline.clone()),
        Some(before) if before.current().map(|row| row.text) != step => step.map(str::to_owned),
        Some(_) => None,
    }
}

/// The bar in whole percent, which is as often as its value is reported.
pub fn percent(screen: &Screen) -> Option<i32> {
    screen.bar.map(|bar| (bar.position * 100 / BAR_END) as i32)
}

/// Something to tell UI Automation once the window is not busy.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// Read this out.
    Announce(String),
    /// The parts changed.
    Structure,
    /// The bar moved, in percent.
    Progress(i32, i32),
    /// The keyboard moved to this button.
    Focus(usize),
}

fn runtime_number(part: Part) -> i32 {
    match part {
        Part::Root => 0,
        Part::Headline => 1,
        Part::Reason => 2,
        Part::Bar => 3,
        Part::Note => 4,
        Part::Row(index) => 10 + index as i32,
        Part::Button(index) => 20 + index as i32,
    }
}

/// A provider for one part. One type for all, with the patterns each
/// part has offered through `GetPatternProvider`.
///
/// The state is sound to share only when every call arrives on the
/// window's thread. That holds because of three things together:
/// `ProviderOptions` asks for `UseComThreading`, the thread is a
/// single-threaded apartment (`Window::open` fails unless
/// `initialise_com` made it one), and `Agile = false` below. `implement`
/// makes an object agile by default: it answers `IAgileObject` and a
/// free-threaded `IMarshal`, so marshalling it into another apartment
/// hands over the raw pointer and UI Automation's worker threads call the
/// provider directly, racing the window. Without agility COM gives them
/// a proxy, and the call comes back to the window's thread through its
/// message loop. `Agile = false` does not enforce the affinity by itself
/// (in the multithreaded apartment it changes nothing); the STA does.
#[implement(
    IRawElementProviderSimple,
    IRawElementProviderFragment,
    IRawElementProviderFragmentRoot,
    IInvokeProvider,
    IRangeValueProvider,
    Agile = false
)]
struct Element {
    shared: Arc<Shared>,
    part: Part,
}

/// A SAFEARRAY of 32-bit integers that is destroyed unless it is handed
/// on, so that a failure halfway through filling it does not leak it.
struct IntegerVector(*mut SAFEARRAY);

impl IntegerVector {
    /// A vector holding `values`.
    fn of(values: &[i32]) -> Result<Self> {
        let length = u32::try_from(values.len()).map_err(|_| Error::from(E_INVALIDARG))?;
        // SAFETY: a new vector of `length` 32-bit integers, owned from here.
        let array = unsafe { SafeArrayCreateVector(VT_I4, 0, length) };
        if array.is_null() {
            // The function sets no last error; it fails only for memory.
            return Err(Error::from(E_OUTOFMEMORY));
        }
        let vector = Self(array);
        for (index, value) in (0..).zip(values) {
            // SAFETY: the vector holds `values.len()` integers and `index`
            // is below that; `value` lives through the call, which copies it.
            unsafe { SafeArrayPutElement(vector.0, &index, std::ptr::from_ref(value).cast()) }?;
        }
        Ok(vector)
    }

    /// Hands the array to the caller, who must destroy it.
    fn into_raw(self) -> *mut SAFEARRAY {
        ManuallyDrop::new(self).0
    }
}

impl Drop for IntegerVector {
    fn drop(&mut self) {
        // SAFETY: the array made in `of`, which nobody else holds: `into_raw`
        // skips this drop when it gives the array away.
        _ = unsafe { SafeArrayDestroy(self.0) };
    }
}

/// No element: a null pointer and success, as UI Automation reads it.
fn none<T>() -> Result<T> {
    Err(Error::empty())
}

fn element(shared: &Arc<Shared>, part: Part) -> IRawElementProviderFragment {
    Element { shared: Arc::clone(shared), part }.into()
}

fn simple(shared: &Arc<Shared>, part: Part) -> IRawElementProviderSimple {
    Element { shared: Arc::clone(shared), part }.into()
}

impl Element {
    fn with_view<T>(&self, read: impl FnOnce(&View) -> T) -> Option<T> {
        #[cfg(test)]
        self.shared.read_on.lock().expect("the test hook's lock").push(std::thread::current().id());
        let view = self.shared.view.try_borrow().ok()?;
        view.as_ref().map(read)
    }

    fn root(&self) -> Result<IRawElementProviderFragment> {
        let root = self.shared.root.try_borrow().ok().and_then(|root| root.clone());
        match root {
            Some(root) => root.cast(),
            None => Ok(element(&self.shared, Part::Root)),
        }
    }
}

impl IRawElementProviderSimple_Impl for Element_Impl {
    fn ProviderOptions(&self) -> Result<ProviderOptions> {
        // Called on the window's thread, as COM's single-threaded
        // apartment would.
        Ok(ProviderOptions_ServerSideProvider | ProviderOptions_UseComThreading)
    }

    fn GetPatternProvider(&self, pattern: UIA_PATTERN_ID) -> Result<IUnknown> {
        let has = match self.part {
            Part::Button(_) => pattern == UIA_InvokePatternId,
            Part::Bar => pattern == UIA_RangeValuePatternId,
            _ => false,
        };
        if !has {
            return none();
        }
        simple(&self.shared, self.part).cast()
    }

    #[expect(non_upper_case_globals, reason = "Windows names its property IDs in mixed case")]
    fn GetPropertyValue(&self, property: UIA_PROPERTY_ID) -> Result<VARIANT> {
        let part = self.part;
        let value = self.with_view(|view| match property {
            UIA_NamePropertyId if part != Part::Root => {
                VARIANT::from(name(&view.screen, part, view.language).as_str())
            }
            UIA_ControlTypePropertyId => match part {
                Part::Root => VARIANT::default(),
                Part::Bar => VARIANT::from(UIA_ProgressBarControlTypeId.0),
                Part::Button(_) => VARIANT::from(UIA_ButtonControlTypeId.0),
                _ => VARIANT::from(UIA_TextControlTypeId.0),
            },
            UIA_HeadingLevelPropertyId if part == Part::Headline => VARIANT::from(HeadingLevel1.0),
            UIA_AutomationIdPropertyId => match part {
                Part::Button(index) => {
                    match view.screen.buttons.get(index).map(|button| button.command) {
                        Some(Command::OpenApp) => VARIANT::from("OpenApp"),
                        Some(Command::Close) => VARIANT::from("Close"),
                        None => VARIANT::default(),
                    }
                }
                Part::Bar => VARIANT::from("Progress"),
                _ => VARIANT::default(),
            },
            UIA_IsKeyboardFocusablePropertyId if matches!(part, Part::Button(_)) => {
                VARIANT::from(true)
            }
            UIA_HasKeyboardFocusPropertyId if matches!(part, Part::Button(_)) => {
                VARIANT::from(Some(part) == view.focus.map(Part::Button))
            }
            UIA_IsEnabledPropertyId if part != Part::Root => VARIANT::from(true),
            _ => VARIANT::default(),
        });
        Ok(value.unwrap_or_default())
    }

    fn HostRawElementProvider(&self) -> Result<IRawElementProviderSimple> {
        match (self.part, self.with_view(|view| view.window)) {
            // SAFETY: the window is live while its view is set.
            (Part::Root, Some(window)) => unsafe { UiaHostProviderFromHwnd(window) },
            _ => none(),
        }
    }
}

impl IRawElementProviderFragment_Impl for Element_Impl {
    #[expect(non_upper_case_globals, reason = "Windows names its directions in mixed case")]
    fn Navigate(&self, direction: NavigateDirection) -> Result<IRawElementProviderFragment> {
        let Some(parts) = self.with_view(|view| parts(&view.screen)) else { return none() };
        let target = match (self.part, direction) {
            (Part::Root, NavigateDirection_FirstChild) => parts.first().copied(),
            (Part::Root, NavigateDirection_LastChild) => parts.last().copied(),
            (Part::Root, _) => None,
            (_, NavigateDirection_Parent) => return self.root(),
            (part, NavigateDirection_NextSibling) => parts
                .iter()
                .position(|&other| other == part)
                .and_then(|at| parts.get(at + 1))
                .copied(),
            (part, NavigateDirection_PreviousSibling) => parts
                .iter()
                .position(|&other| other == part)
                .and_then(|at| at.checked_sub(1))
                .and_then(|at| parts.get(at))
                .copied(),
            _ => None,
        };
        match target {
            Some(part) => Ok(element(&self.shared, part)),
            None => none(),
        }
    }

    fn GetRuntimeId(&self) -> Result<*mut SAFEARRAY> {
        // The root's identity is its window's.
        if self.part == Part::Root {
            return Ok(std::ptr::null_mut());
        }
        Ok(IntegerVector::of(&[UiaAppendRuntimeId as i32, runtime_number(self.part)])?.into_raw())
    }

    fn BoundingRectangle(&self) -> Result<UiaRect> {
        let part = self.part;
        let found =
            self.with_view(|view| rect_of(&view.layout, part).map(|rect| (view.window, rect)));
        let Some(Some((window, rect))) = found else { return Ok(UiaRect::default()) };
        // A window that is gone puts the origin at 0, 0.
        let origin = WindowHandle(window).client_to_screen(POINT::default()).unwrap_or_default();
        let scale = f64::from(dpi_of(window)) / 96.0;
        Ok(UiaRect {
            left: f64::from(origin.x) + f64::from(rect.x) * scale,
            top: f64::from(origin.y) + f64::from(rect.y) * scale,
            width: f64::from(rect.width) * scale,
            height: f64::from(rect.height) * scale,
        })
    }

    fn GetEmbeddedFragmentRoots(&self) -> Result<*mut SAFEARRAY> {
        Ok(std::ptr::null_mut())
    }

    fn SetFocus(&self) -> Result<()> {
        Ok(())
    }

    fn FragmentRoot(&self) -> Result<IRawElementProviderFragmentRoot> {
        self.root()?.cast()
    }
}

impl IRawElementProviderFragmentRoot_Impl for Element_Impl {
    fn ElementProviderFromPoint(&self, x: f64, y: f64) -> Result<IRawElementProviderFragment> {
        let found = self.with_view(|view| {
            let screen = POINT { x: x as i32, y: y as i32 };
            // A window that is gone leaves the point as it was.
            let point = WindowHandle(view.window).screen_to_client(screen).unwrap_or(screen);
            let scale = 96.0 / dpi_of(view.window) as f32;
            part_at(&view.screen, &view.layout, point.x as f32 * scale, point.y as f32 * scale)
        });
        match found.flatten() {
            Some(part) => Ok(element(&self.shared, part)),
            None => self.root(),
        }
    }

    fn GetFocus(&self) -> Result<IRawElementProviderFragment> {
        match self.with_view(|view| view.focus).flatten() {
            Some(index) => Ok(element(&self.shared, Part::Button(index))),
            None => none(),
        }
    }
}

impl IInvokeProvider_Impl for Element_Impl {
    fn Invoke(&self) -> Result<()> {
        let (Part::Button(index), Some(window)) = (self.part, self.with_view(|view| view.window))
        else {
            return Err(Error::from_hresult(windows::Win32::Foundation::E_FAIL));
        };
        // Pressed by the window itself, outside this call, as a click is.
        // SAFETY: a live window; the message carries only an index.
        unsafe { PostMessageW(Some(window), INVOKE_MESSAGE, WPARAM(index), LPARAM(0)) }
    }
}

impl IRangeValueProvider_Impl for Element_Impl {
    fn SetValue(&self, _value: f64) -> Result<()> {
        Err(Error::from_hresult(windows::Win32::Foundation::E_ACCESSDENIED))
    }

    fn Value(&self) -> Result<f64> {
        Ok(self.with_view(|view| percent(&view.screen)).flatten().map_or(0.0, f64::from))
    }

    fn IsReadOnly(&self) -> Result<BOOL> {
        Ok(BOOL(1))
    }

    fn Maximum(&self) -> Result<f64> {
        Ok(100.0)
    }

    fn Minimum(&self) -> Result<f64> {
        Ok(0.0)
    }

    fn LargeChange(&self) -> Result<f64> {
        Ok(0.0)
    }

    fn SmallChange(&self) -> Result<f64> {
        Ok(0.0)
    }
}

/// The window's side of it. It stays on the window's thread: the `Send` and
/// `Sync` that `Shared` claims for the COM toolkit must not reach safe code
/// through this handle, so the marker makes it neither.
#[derive(Clone)]
pub struct Access {
    shared: Arc<Shared>,
    /// A raw pointer is neither `Send` nor `Sync`, which `Arc<Shared>` alone
    /// would make this type.
    not_thread_safe: PhantomData<*const ()>,
}

/// Compile-time proof that [`Access`] is not `Send`. The call is ambiguous,
/// and so does not compile, when `Access` implements `Send`, because both
/// impls then apply.
const _: () = {
    trait AmbiguousIfSend<Marker> {
        fn check() {}
    }
    impl<T: ?Sized> AmbiguousIfSend<()> for T {}
    impl<T: ?Sized + Send> AmbiguousIfSend<u8> for T {}
    let _ = <Access as AmbiguousIfSend<_>>::check;
};

impl Access {
    /// Nothing on show yet.
    pub fn new() -> Self {
        Self { shared: Arc::new(Shared::default()), not_thread_safe: PhantomData }
    }

    /// The window now shows `view`.
    pub fn update(&self, view: View) {
        if let Ok(mut shown) = self.shared.view.try_borrow_mut() {
            *shown = Some(view);
        }
    }

    /// Only the bar moved, to `bar`.
    pub fn move_bar(&self, bar: Option<Bar>) {
        if let Ok(mut shown) = self.shared.view.try_borrow_mut()
            && let Some(view) = shown.as_mut()
        {
            view.screen.bar = bar;
        }
    }

    /// The keyboard is now on `focus`.
    pub fn focus(&self, focus: Option<usize>) {
        if let Ok(mut shown) = self.shared.view.try_borrow_mut()
            && let Some(view) = shown.as_mut()
        {
            view.focus = focus;
        }
    }

    fn root(&self) -> IRawElementProviderSimple {
        let mut root = self.shared.root.borrow_mut();
        root.get_or_insert_with(|| simple(&self.shared, Part::Root)).clone()
    }

    /// Answers WM_GETOBJECT.
    pub fn answer(
        &self,
        window: HWND,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        let root = self.root();
        // SAFETY: the window's own message, answered with its root.
        unsafe { UiaReturnRawElementProvider(window, wparam, lparam, &root) }
    }

    /// Tells UI Automation of `events`, when anyone listens.
    pub fn raise(&self, events: Vec<Event>) {
        // SAFETY: only reads whether a client is connected.
        if events.is_empty() || !unsafe { UiaClientsAreListening() }.as_bool() {
            return;
        }
        let root = self.root();
        for event in events {
            match event {
                Event::Announce(text) => {
                    // SAFETY: a live provider and two strings for the call.
                    _ = unsafe {
                        UiaRaiseNotificationEvent(
                            &root,
                            NotificationKind_ActionCompleted,
                            NotificationProcessing_ImportantMostRecent,
                            &BSTR::from(text),
                            &BSTR::from("SysPilotUpdate"),
                        )
                    };
                }
                Event::Structure => {
                    // SAFETY: the root, whose runtime ID is its window's.
                    _ = unsafe {
                        UiaRaiseStructureChangedEvent(
                            &root,
                            StructureChangeType_ChildrenInvalidated,
                            std::ptr::null_mut(),
                            0,
                        )
                    };
                }
                Event::Progress(old, new) => {
                    let bar = simple(&self.shared, Part::Bar);
                    // SAFETY: a live provider and two values for the call.
                    _ = unsafe {
                        UiaRaiseAutomationPropertyChangedEvent(
                            &bar,
                            UIA_RangeValueValuePropertyId,
                            &VARIANT::from(f64::from(old)),
                            &VARIANT::from(f64::from(new)),
                        )
                    };
                }
                Event::Focus(index) => {
                    let button = simple(&self.shared, Part::Button(index));
                    // SAFETY: a live provider.
                    _ = unsafe {
                        UiaRaiseAutomationEvent(&button, UIA_AutomationFocusChangedEventId)
                    };
                }
            }
        }
    }

    /// The window is going: providers still held by clients answer
    /// nothing from now on.
    pub fn disconnect(&self, window: HWND) {
        if let Ok(mut view) = self.shared.view.try_borrow_mut() {
            *view = None;
        }
        let root = self.shared.root.borrow_mut().take();
        // SAFETY: tells UI Automation the window has no provider any more.
        unsafe {
            UiaReturnRawElementProvider(
                window,
                WPARAM(0),
                LPARAM(0),
                None::<&IRawElementProviderSimple>,
            )
        };
        if let Some(root) = root {
            // SAFETY: the provider this window handed out.
            _ = unsafe { UiaDisconnectProvider(&root) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use windows::Win32::System::Com::Marshal::{CoMarshalInterThreadInterfaceInStream, IMarshal};
    use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
    use windows::Win32::System::Com::{
        COINIT_MULTITHREADED, CoInitializeEx, IAgileObject, IStream,
    };
    use windows::Win32::System::Ole::{
        SafeArrayGetElement, SafeArrayGetLBound, SafeArrayGetUBound,
    };
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW};

    use super::*;
    use crate::layout::{GRID, lay_out};
    use crate::watch::Step;
    use crate::win32::initialise_com;

    #[test]
    fn parts_are_read_in_the_order_they_are_drawn() {
        let screen = Screen::working(None, Step::Installing, 400, Language::English);
        assert_eq!(
            parts(&screen),
            [
                Part::Headline,
                Part::Row(0),
                Part::Row(1),
                Part::Row(2),
                Part::Bar,
                Part::Note,
                Part::Button(0)
            ]
        );
        let failed = Screen::failed("h", "r", true, None, Language::English);
        assert_eq!(
            parts(&failed),
            [Part::Headline, Part::Reason, Part::Button(0), Part::Button(1)]
        );
    }

    #[test]
    fn a_step_is_read_with_where_it_stands() {
        let screen = Screen::working(None, Step::Installing, 400, Language::English);
        assert_eq!(
            name(&screen, Part::Row(0), Language::English),
            "Download and check the new version, done"
        );
        assert_eq!(name(&screen, Part::Row(1), Language::English), "Install it, in progress");
        assert_eq!(
            name(&screen, Part::Row(2), Language::English),
            "Start SysPilot again, not started"
        );
        let failed = Screen::failed("h", "r", false, Some(&screen), Language::English);
        assert_eq!(name(&failed, Part::Row(1), Language::English), "Install it, stopped here");
        assert_eq!(name(&failed, Part::Button(0), Language::English), "Close");

        let pt = Screen::working(None, Step::Installing, 400, Language::PortugueseBrazil);
        assert_eq!(
            name(&pt, Part::Row(0), Language::PortugueseBrazil),
            "Baixar e verificar a nova versão, concluído"
        );
        assert_eq!(name(&pt, Part::Row(1), Language::PortugueseBrazil), "Instalar, em andamento");
        assert_eq!(name(&pt, Part::Bar, Language::PortugueseBrazil), "Progresso da atualização");
    }

    #[test]
    fn the_first_screen_says_what_runs_and_each_new_step_is_told() {
        let preparing = Screen::working(Some("0.3.1"), Step::Preparing, 100, Language::English);
        assert_eq!(
            announcement(None, &preparing).as_deref(),
            Some("Updating SysPilot to 0.3.1. Download and check the new version")
        );
        let moved = Screen::working(Some("0.3.1"), Step::Preparing, 200, Language::English);
        assert_eq!(announcement(Some(&preparing), &moved), None, "(bar moved): expected silence");
        let installing = Screen::working(Some("0.3.1"), Step::Installing, 400, Language::English);
        assert_eq!(announcement(Some(&moved), &installing).as_deref(), Some("Install it"));
        let done = Screen::done(Some("0.3.1"), Language::English);
        assert_eq!(
            announcement(Some(&installing), &done).as_deref(),
            Some("SysPilot 0.3.1 is installed")
        );
    }

    #[test]
    fn a_failure_is_told_with_its_reason_once() {
        let before = Screen::working(None, Step::Installing, 400, Language::English);
        let failed = Screen::failed(
            "The update didn't finish",
            "Because.",
            true,
            Some(&before),
            Language::English,
        );
        assert_eq!(
            announcement(Some(&before), &failed).as_deref(),
            Some("The update didn't finish. Because.")
        );
        assert_eq!(announcement(Some(&failed), &failed), None, "(same failure): expected silence");
    }

    #[test]
    fn the_bar_is_read_in_whole_percent() {
        assert_eq!(
            percent(&Screen::working(None, Step::Installing, 612, Language::English)),
            Some(61)
        );
        assert_eq!(percent(&Screen::done(None, Language::English)), Some(100));
        assert_eq!(percent(&Screen::failed("h", "r", false, None, Language::English)), None);
    }

    /// The integers of a SAFEARRAY made by [`IntegerVector`], which it
    /// destroys.
    fn drain(array: *mut SAFEARRAY) -> Vec<i32> {
        // SAFETY: a live one-dimensional array of integers, as the tests make.
        let low = unsafe { SafeArrayGetLBound(array, 1) }.expect("lower bound");
        // SAFETY: as above.
        let high = unsafe { SafeArrayGetUBound(array, 1) }.expect("upper bound");
        let values = (low..=high)
            .map(|index| {
                let mut value = 0_i32;
                // SAFETY: `index` is inside the array and `value` takes one integer.
                unsafe { SafeArrayGetElement(array, &index, (&raw mut value).cast()) }
                    .expect("an element inside the array");
                value
            })
            .collect();
        // SAFETY: the array is no longer used.
        _ = unsafe { SafeArrayDestroy(array) };
        values
    }

    #[test]
    fn a_vector_holds_the_integers_it_was_made_of() {
        let vector = IntegerVector::of(&[7, -3, 0]).expect("a vector of three integers");
        assert_eq!(drain(vector.into_raw()), [7, -3, 0], "(vector's elements)");
    }

    #[test]
    fn an_element_has_the_runtime_id_of_its_part() {
        let shared = Arc::new(Shared::default());
        let bar = element(&shared, Part::Bar);
        // SAFETY: a live provider, asked as UI Automation does.
        let array = unsafe { bar.GetRuntimeId() }.expect("a runtime ID");
        assert_eq!(
            drain(array),
            [UiaAppendRuntimeId as i32, runtime_number(Part::Bar)],
            "(bar's runtime ID)"
        );
        let root = element(&shared, Part::Root);
        // SAFETY: as above.
        let none = unsafe { root.GetRuntimeId() }.expect("the root's runtime ID");
        assert!(
            none.is_null(),
            "(root's runtime ID): expected null, the window's | received: {none:?}"
        );
    }

    #[test]
    fn a_provider_is_not_agile_and_has_no_free_threaded_marshaller() {
        let shared = Arc::new(Shared::default());
        let provider = simple(&shared, Part::Bar);
        assert!(
            provider.cast::<IAgileObject>().is_err(),
            "(provider's IAgileObject): expected E_NOINTERFACE | received: an agile object"
        );
        assert!(
            provider.cast::<IMarshal>().is_err(),
            "(provider's IMarshal): expected E_NOINTERFACE | received: a marshaller"
        );
    }

    /// An interface pointer on its way to another apartment.
    struct InTransit(IStream);

    // SAFETY: the stream holds the marshalled form of an interface, made to
    // be read once by another apartment; nobody uses it on this thread
    // after the hand-over.
    unsafe impl Send for InTransit {}

    #[test]
    fn a_provider_used_from_another_apartment_is_called_on_the_window_thread() {
        initialise_com().expect("COM on the test thread");
        let shared = Arc::new(Shared::default());
        let provider = simple(&shared, Part::Bar);
        // SAFETY: a live interface of the IID it is marshalled as.
        let stream = unsafe {
            CoMarshalInterThreadInterfaceInStream(&IRawElementProviderSimple::IID, &provider)
        }
        .expect("marshal the provider into a stream");
        let transit = InTransit(stream);
        let worker = std::thread::spawn(move || {
            // SAFETY: no reserved argument; this thread has no COM yet.
            unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
                .ok()
                .expect("a multithreaded apartment for the worker");
            // Move the whole wrapper in (a closure would capture only the
            // field, which is not `Send`). The call below releases the
            // stream itself, so ours must not.
            let transit = transit;
            let stream = ManuallyDrop::new(transit.0);
            // SAFETY: the stream was made by the marshal above and is read
            // once; `stream` is never dropped, so the release the call does
            // is the only one.
            let reached: IRawElementProviderSimple =
                unsafe { CoGetInterfaceAndReleaseStream(&*stream) }
                    .expect("the provider in the worker's apartment");
            // SAFETY: a live provider, asked as a UI Automation worker would.
            unsafe { reached.GetPropertyValue(UIA_NamePropertyId) }
                .expect("the name, through whatever COM handed over");
        });
        // Calls into this apartment arrive as messages: pump them until the
        // worker is done, as the window's loop does.
        let started = Instant::now();
        while !worker.is_finished() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "(worker's call): expected it back within 10 s | received: no answer"
            );
            let mut message = MSG::default();
            // SAFETY: a message buffer of our own; no window filter.
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                // SAFETY: a message just taken from this thread's queue.
                unsafe { DispatchMessageW(&message) };
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        worker.join().expect("the worker finished");
        let read_on = shared.read_on.lock().expect("the test hook's lock").clone();
        assert_eq!(
            read_on,
            [std::thread::current().id()],
            "(threads that read the view): expected only the window's, once | received: {read_on:?}"
        );
    }

    #[test]
    fn a_point_finds_the_part_drawn_there() {
        let screen = Screen::failed("h", "r", true, None, Language::English);
        let layout = lay_out(&screen, &GRID);
        let close = layout.buttons[1];
        assert_eq!(part_at(&screen, &layout, close.x + 2.0, close.y + 2.0), Some(Part::Button(1)));
        let headline = layout.headline;
        assert_eq!(
            part_at(&screen, &layout, headline.x + 1.0, headline.y + 1.0),
            Some(Part::Headline)
        );
        assert_eq!(
            part_at(&screen, &layout, 1.0, 1.0),
            None,
            "(window's corner): expected nothing"
        );
    }
}
