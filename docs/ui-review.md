# UI review

How the app's look and behaviour are checked before a release. The review is
done on screenshots of demo mode, so it needs no service and changes nothing
on the machine.

## Capturing

```powershell
cargo build -p syspilot-ui
cargo xtask capture-pages
cargo xtask capture-pages --scenario no-driver --pages home,sensors,settings
cargo xtask capture-pages --scenario standard-user --pages home,privacy,custom-actions,settings
cargo xtask capture-pages --scenario stopped --pages home --levels simple
```

This writes one PNG per page, level, theme and scenario to `target/ui-shots`
(68 for the commands above). It needs an interactive desktop. Flows that need
a click are driven by accessible name:

```powershell
cargo xtask drive-app --process-id <pid> --name 'Turn off Spectre variant 2 and Meltdown mitigations' --action toggle
cargo xtask capture-window --process-id <pid> --path target/ui-shots/confirm.png
```

Both tasks find the window through `xtask/src/window.rs`, which picks the
visible `SysPilot - <page>` window: an elevated process also owns a 50x50
overlay, which a search for any visible window can return.

## Checklist

For every screenshot:

1. **Spacing.** Gaps are the tokens in `crates/ui/src/widgets.rs` (4, 8, 12,
   24). Cards in a list share one left and one right edge.
2. **Type.** Five sizes only: caption 12, body 14, subtitle 20, title 28,
   figure 32. One title per page.
3. **Tokens.** No colour or size is written in a page; pages use `widgets`.
4. **States.** The page makes sense when it is loading, empty, populated,
   failed, without the driver, without administrator rights and with the
   service stopped.
5. **Overflow.** Long tweak titles and registry paths wrap; nothing is cut
   off or runs under a switch.
6. **Contrast.** Text and badges are readable in both themes; a state is
   never told by colour alone (badges have words, dots have a caption).
7. **Wording.** Terms and verbs are the ones in the
   [glossary](ui-glossary.md); sentence case; no jargon at the Simple level.
8. **Levels.** Simple and Advanced look like one product: the same row,
   with more detail in it.
9. **Weakening settings.** They exist only at the Advanced level and ask for
   confirmation, stating the risk.

Accessibility, per page at the Advanced level:

```powershell
cargo xtask drive-app --process-id <pid> --unnamed
```

must print nothing: every control the keyboard can reach has an accessible
name. Tab order follows reading order, which WinUI gives a layout that is
built top to bottom.

A page with a text box or a dialog also gets its keys pressed: type in the box
(UI Automation's value pattern), press Enter and Escape with the keyboard and
compare with decision 62. The table there says what each box does; a dialog
that deletes, and the one for a tweak that weakens security, must stay open on
Cancel, so Enter in it keeps everything.

## What is not covered

- **Display scaling.** Captures are taken at the desktop's scale. 150 % and
  200 % need the system setting changed, which the capture does not do.
  WinUI lays out in device-independent units, so problems here would be
  layout overflow, which the 1196-pixel-wide captures already stress.
- **High contrast.** The capture scripts do not turn a contrast theme on,
  because it is a system setting. Under one, the app asks Windows
  (`SPI_GETHIGHCONTRAST`) and drops its own colours: state text keeps the
  system text colour, badge fills give way to an outline, and the dots and
  sparklines are drawn with the text brush, which WinUI maps to the user's
  contrast colours. Unit tests pin that palette, and it was seen once on
  screen (see the record). The check runs at start and on each theme
  change; if Windows reports no theme change, the app picks up a contrast
  theme on its next start. To look again, turn on a contrast theme in
  Settings > Accessibility > Contrast themes and open the app.
- **Screen readers.** Names are checked through UI Automation; the app has
  not been listened to with Narrator.

## Record

| Date | Captures | Findings | Fixed |
| ---- | -------- | -------- | ----- |
| 2026-11-23 | Every page, both levels, dark | Pages shrank to their content's width; filter box stretched | Yes |
| 2026-11-23 | Sensors on a 28-thread processor | 28 per-thread rows buried everything else | Yes: folded per device |
| 2026-11-23 | History | A day count read "1 d 0 h" | Yes |
| 2026-11-23 | 68: both themes, both levels, four scenarios | Custom action form hints described a per-user text value while the form starts on a machine-wide number | Yes |
| 2026-11-23 | Accessibility, seven pages | The expander of every tweak row (22 on Privacy) had no accessible name | Yes |
| 2026-11-23 | Tweak pages again after the fix | None | |
| 2026-11-23 | Code review for contrast themes; light captures after the change | Fixed state colours overrode a contrast theme's colours | Yes: the palette defers to the system |
| 2026-11-23 | Night sky contrast theme, installed product, Sensors and Security at the Advanced level | None: system colours throughout, badges outlined, sparklines in the text colour | |
| 2026-11-25 | Tuning: dark and light, the held-back, standard-user and nothing-to-tune scenarios, and a real Radeon RX 550 through a test instance | State tables left an empty line under every value and centred the boxes in their column; a table with no voltages showed a column of dashes; a device that is not found repeated its key as a caption | Yes |
| 2026-11-25 | Tuning driven through UI Automation on the real card: enter a power limit, Save, turn tuning off | None: every box and the switch are named, the entry showed as not saved, the card took the value and went back to its default | |
| 2026-11-27 | All 11 pages in dark and light, Simple and Advanced, plus standard-user, fan-control, tuning-held, tuning-none, and interactive Tuning slider sync + `-Unnamed` across all pages | Text links were indented by WinUI's default button padding; numeric controls lacked sliders; Settings Level was static text; Home attention cards and Right now lacked navigation actions; filter lacked Clear and match count; Sensors device headings lacked top gap | Yes |
| 2026-11-28 | Power, new: dark and light, Simple and Advanced, the power-held scenario, scrolled through UI Automation to every section; Rename and Remove driven through UI Automation | The held-back state showed twice, as its banner and again as a problem | Yes: the status says it once, through `held_back` |
| 2026-12-01 | Every page, Advanced, dark, resized to 440, 500 and 640 px wide | Sensors rows left the name 16 px at 640 px and broke it by letter; no other page broke down at those widths | Yes: a row that can't give its name 160 px goes in two lines |
| 2026-12-01 | Every page, Simple and Advanced, dark, at 500 and 640 px; the window resized to 320 px with and without a least size | Without one the window went to 320 px: Home's figures wrapped by letter and the title bar's check box ran under the caption buttons | Yes: the window can't go under 500 by 400 px ([decision 44](decisions.md#44-the-window-has-a-least-size-of-500-by-400)) |
| 2026-12-01 | Home (both levels), Sensors with the first group folded open and Custom actions (Advanced), dark, at 500, 640 and 1180 px; edges read with UI Automation | The Home category tiles cut off their count line; the rows of a folded Sensors group were narrower than the card's rows and centered; the custom action form's boxes ended 2 px past the card's padding edge in a page column under 554 px | Yes: the tiles grow with their text; the folded rows and the form take the inside of a card ([decision 45](decisions.md#45-a-folded-sensors-group-stretches-its-rows-across-the-control)) |
| 2026-12-02 | Enter and Escape in the filter, the custom action form, the rename box, the new plan box and the six dialogs, in `--demo` on a CI runner (keyboard events, text set through UI Automation), on main and on the change; `-Unnamed` on Custom actions, Power and Privacy | On main no text box took either key; every dialog already closed on Escape, and Enter pressed its focused button (Cancel for the three that delete) | Yes: the text boxes take Enter and Escape ([decision 62](decisions.md#62-enter-and-escape-in-the-text-boxes-go-through-a-border-the-dialogs-keep-their-own-keys)); the dialogs are unchanged |
| 2026-12-30 | Every page, both levels, both themes, plus the no-driver, standard-user, stopped and update-available scenarios; then the usual workflows driven through UI Automation: from a problem on Home to its setting, finding a setting, editing a process and saving rules, languages and keyboards, a custom action with empty boxes; wide and at 520 px, in English and in parts in the other three languages; `--unnamed` on eight pages | "Open Security" at the Simple level led to an empty page; a setting was found only by who knew its page; the process list had one order; "Remove" of a language and of its keyboard looked the same; the history had no dates; texts that repeated or contradicted what stood beside them | Yes: [decision 108](decisions.md#108-find-a-setting-shows-its-results-in-place-of-the-page) for finding a setting. Open: the process history is in English only (#660) |
