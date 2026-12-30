//! Operates a running SysPilot window the way assistive technology does.
//!
//! Finds a control by its accessible name through UI Automation and toggles,
//! invokes, selects or expands it: to review flows that need a click, and as
//! a side effect to check that the controls can be reached by name at all.
//! Meant for `syspilot --demo`.

use std::time::Duration;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCondition, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, TreeScope_Descendants,
    UIA_CONTROLTYPE_ID, UIA_ExpandCollapsePatternId, UIA_InvokePatternId,
    UIA_SelectionItemPatternId, UIA_TogglePatternId,
};

use crate::window::wait_for_main_window;

/// What to do with a control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Toggle,
    Invoke,
    Select,
    Expand,
}

impl Action {
    /// The action called `name`, in any case.
    pub fn parse(name: &str) -> Result<Self, String> {
        [Self::Toggle, Self::Invoke, Self::Select, Self::Expand]
            .into_iter()
            .find(|action| format!("{action:?}").eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                format!(
                    "(drive-app): expected toggle, invoke, select or expand after --action | received: {name:?}"
                )
            })
    }

    /// Does it to `element`, or returns `false` when that has no such thing.
    fn perform(self, element: &IUIAutomationElement) -> windows::core::Result<bool> {
        match self {
            Self::Toggle => {
                // SAFETY: the element is alive and COM is initialised.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)
                };
                let Ok(pattern) = pattern else { return Ok(false) };
                // SAFETY: the pattern is alive.
                unsafe { pattern.Toggle() }?;
            }
            Self::Invoke => {
                // SAFETY: as above.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                };
                let Ok(pattern) = pattern else { return Ok(false) };
                // SAFETY: the pattern is alive.
                unsafe { pattern.Invoke() }?;
            }
            Self::Select => {
                // SAFETY: as above.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                        UIA_SelectionItemPatternId,
                    )
                };
                let Ok(pattern) = pattern else { return Ok(false) };
                // SAFETY: the pattern is alive.
                unsafe { pattern.Select() }?;
            }
            Self::Expand => {
                // SAFETY: as above.
                let pattern = unsafe {
                    element.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                        UIA_ExpandCollapsePatternId,
                    )
                };
                let Ok(pattern) = pattern else { return Ok(false) };
                // SAFETY: the pattern is alive.
                unsafe { pattern.Expand() }?;
            }
        }
        Ok(true)
    }
}

/// What to do with the window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// List the controls that have a name.
    List,
    /// List the app's controls a keyboard user can reach that have none.
    /// Nothing listed means there is none.
    Unnamed,
    /// Do something to the control with this name.
    Act { name: String, action: Action },
}

impl Request {
    /// The request the flags make. Without a name a search would match the
    /// controls whose name is empty and act on the first one.
    pub fn from_flags(
        list: bool,
        unnamed: bool,
        name: Option<&str>,
        action: Option<&str>,
    ) -> Result<Self, String> {
        match name {
            _ if list => Ok(Self::List),
            _ if unnamed => Ok(Self::Unnamed),
            Some(name) if !name.is_empty() => Ok(Self::Act {
                name: name.to_owned(),
                action: action.map_or(Ok(Action::Invoke), Action::parse)?,
            }),
            _ => Err(
                "(drive-app): expected --name with the accessible name of a control, or --list, or --unnamed | received: no name"
                    .to_owned(),
            ),
        }
    }
}

/// `UIA_*ControlTypeId` by value, from 50000.
const CONTROL_TYPES: [&str; 41] = [
    "Button",
    "Calendar",
    "CheckBox",
    "ComboBox",
    "Edit",
    "Hyperlink",
    "Image",
    "ListItem",
    "List",
    "Menu",
    "MenuBar",
    "MenuItem",
    "ProgressBar",
    "RadioButton",
    "ScrollBar",
    "Slider",
    "Spinner",
    "StatusBar",
    "Tab",
    "TabItem",
    "Text",
    "ToolBar",
    "ToolTip",
    "Tree",
    "TreeItem",
    "Custom",
    "Group",
    "Thumb",
    "DataGrid",
    "DataItem",
    "Document",
    "SplitButton",
    "Window",
    "Pane",
    "Header",
    "HeaderItem",
    "Table",
    "TitleBar",
    "Separator",
    "SemanticZoom",
    "AppBar",
];

fn control_type_name(kind: UIA_CONTROLTYPE_ID) -> &'static str {
    let index = kind.0.checked_sub(50000).and_then(|index| usize::try_from(index).ok());
    index.and_then(|index| CONTROL_TYPES.get(index)).copied().unwrap_or("Unknown")
}

/// The descendants of `window`, in the order of the tree.
fn descendants(window: HWND) -> windows::core::Result<Vec<IUIAutomationElement>> {
    // SAFETY: COM stays initialised until the process ends; it being so
    // already, in whichever mode, is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // SAFETY: COM is initialised.
    let automation: IUIAutomation =
        unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }?;
    // SAFETY: the object is alive; a window that is gone is an error.
    let root = unsafe { automation.ElementFromHandle(window) }?;
    // SAFETY: the object is alive.
    let everything: IUIAutomationCondition = unsafe { automation.CreateTrueCondition() }?;
    // SAFETY: the objects are alive.
    let found = unsafe { root.FindAll(TreeScope_Descendants, &everything) }?;
    // SAFETY: the array is alive.
    let count = unsafe { found.Length() }?;
    (0..count)
        .map(|index| {
            // SAFETY: the index is under the array's length.
            unsafe { found.GetElement(index) }
        })
        .collect()
}

fn name_of(element: &IUIAutomationElement) -> String {
    // SAFETY: the element is alive; one that left the tree is an error.
    unsafe { element.CurrentName() }.map(|name| String::from_utf16_lossy(&name)).unwrap_or_default()
}

fn type_of(element: &IUIAutomationElement) -> &'static str {
    // SAFETY: as in `name_of`.
    unsafe { element.CurrentControlType() }.map_or("Unknown", control_type_name)
}

fn takes_focus(element: &IUIAutomationElement) -> bool {
    // SAFETY: as in `name_of`.
    unsafe { element.CurrentIsKeyboardFocusable() }.is_ok_and(|focusable| focusable.as_bool())
}

/// Whether Windows made the element and not the app, whose controls are all
/// XAML: the window's own title bar and the panes that host the app's content
/// count as focusable for UI Automation and never have a name.
fn is_window_frame(element: &IUIAutomationElement) -> bool {
    // SAFETY: as in `name_of`.
    unsafe { element.CurrentFrameworkId() }
        .is_ok_and(|framework| String::from_utf16_lossy(&framework) != "XAML")
}

fn automation_id(element: &IUIAutomationElement) -> String {
    // SAFETY: as in `name_of`.
    unsafe { element.CurrentAutomationId() }
        .map(|id| String::from_utf16_lossy(&id))
        .unwrap_or_default()
}

/// Does what `request` asks to `window` and returns the lines to print.
fn drive_window(window: HWND, request: &Request) -> Result<Vec<String>, String> {
    let failed = |error: windows::core::Error| format!("(UI Automation): {error}");
    let elements = descendants(window).map_err(failed)?;
    match request {
        Request::List => Ok(elements
            .iter()
            .map(|element| (type_of(element), name_of(element)))
            .filter(|(_, name)| !name.is_empty())
            .map(|(kind, name)| format!("{kind:<14} {name}"))
            .collect()),
        Request::Unnamed => Ok(elements
            .iter()
            .filter(|element| takes_focus(element) && name_of(element).is_empty())
            .filter(|element| !is_window_frame(element))
            .map(|element| format!("{} (id \"{}\")", type_of(element), automation_id(element)))
            .collect()),
        Request::Act { name, action } => {
            // Several elements can share a name (a row and the switch inside
            // it); the one that supports the action is the one meant.
            for element in elements.iter().filter(|element| name_of(element) == *name) {
                if action.perform(element).map_err(failed)? {
                    return Ok(vec![format!("{action:?} '{name}'")]);
                }
            }
            Err(format!(
                "(control): expected a control named '{name}' that supports {action:?} | received: none"
            ))
        }
    }
}

/// Does what `request` asks to the SysPilot window of a process.
pub fn drive_app(process_id: u32, limit: Duration, request: &Request) -> Result<(), String> {
    let window = wait_for_main_window(process_id, limit)?;
    for line in drive_window(window, request)? {
        println!("{line}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_needs_something_to_act_on() {
        let nameless = "(drive-app): expected --name with the accessible name of a control, or --list, or --unnamed | received: no name";
        for name in [None, Some("")] {
            assert_eq!(Request::from_flags(false, false, name, None).unwrap_err(), nameless);
        }
        assert_eq!(Request::from_flags(true, false, None, None), Ok(Request::List));
        assert_eq!(Request::from_flags(false, true, None, None), Ok(Request::Unnamed));
        let act = |action| Request::Act { name: "Save".to_owned(), action };
        assert_eq!(Request::from_flags(false, false, Some("Save"), None), Ok(act(Action::Invoke)));
        assert_eq!(
            Request::from_flags(false, false, Some("Save"), Some("Toggle")),
            Ok(act(Action::Toggle))
        );
        assert_eq!(
            Request::from_flags(false, false, Some("Save"), Some("press")).unwrap_err(),
            "(drive-app): expected toggle, invoke, select or expand after --action | received: \"press\""
        );
    }

    #[test]
    fn control_types_are_named_by_their_id() {
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50000)), "Button");
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50020)), "Text");
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50040)), "AppBar");
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(50041)), "Unknown");
        assert_eq!(control_type_name(UIA_CONTROLTYPE_ID(0)), "Unknown");
    }
}
