# Changelog

Every change to SysPilot, by release. This file is generated from the commit
messages by [git-cliff](https://git-cliff.org); do not edit it by hand.

## [0.7.0](https://github.com/juliopolycarpo/syspilot/compare/v0.6.0...v0.7.0) - 2026-12-16

### Features

- **catalog:** Add NVMe idle timeout and AHCI link power tweaks ([#516](https://github.com/juliopolycarpo/syspilot/pull/516))
- **catalog:** Add NTFS, SMB throughput and Game Mode performance tweaks ([#515](https://github.com/juliopolycarpo/syspilot/pull/515))
- **catalog:** Add update control, RegBack and ARSO reliability tweaks ([#517](https://github.com/juliopolycarpo/syspilot/pull/517))
- **catalog:** Add six security hardening tweaks and five recipes ([#518](https://github.com/juliopolycarpo/syspilot/pull/518))
- **catalog:** Add Click to Do, cloud search and metadata privacy tweaks ([#519](https://github.com/juliopolycarpo/syspilot/pull/519))
- **engine:** Add Launcher::run_output for bounded stdout capture ([#522](https://github.com/juliopolycarpo/syspilot/pull/522))
- **proto:** Add MMAgent configuration, status and protocol types ([#523](https://github.com/juliopolycarpo/syspilot/pull/523))
- **svc:** Add MMAgent job runner and keeper state machine ([#524](https://github.com/juliopolycarpo/syspilot/pull/524))
- **svc:** Wire MMAgent keeper into service loop and CLI ([#526](https://github.com/juliopolycarpo/syspilot/pull/526))
- **text:** Add MMAgent wording and translations ([#527](https://github.com/juliopolycarpo/syspilot/pull/527))
- **ui:** Add MMAgent controls to the Performance page ([#528](https://github.com/juliopolycarpo/syspilot/pull/528))
- **proto:** Report MMAgent settings Windows won't change ([#537](https://github.com/juliopolycarpo/syspilot/pull/537))
- **proto:** Let a catalog entry require another ([#542](https://github.com/juliopolycarpo/syspilot/pull/542))
- **svc:** Keep an entry and what it requires in step ([#543](https://github.com/juliopolycarpo/syspilot/pull/543))
- **ui:** Ask to change a tweak and what it needs together ([#544](https://github.com/juliopolycarpo/syspilot/pull/544))
- **catalog:** Add a weekly Storage Sense cadence ([#546](https://github.com/juliopolycarpo/syspilot/pull/546))
- **catalog:** Add six Windows sign-in, Start and input settings ([#552](https://github.com/juliopolycarpo/syspilot/pull/552))
- **ui:** Show running processes and their scheduling settings ([#554](https://github.com/juliopolycarpo/syspilot/pull/554))
- **svc:** Apply process scheduling settings on launch ([#555](https://github.com/juliopolycarpo/syspilot/pull/555))
- **ui:** Edit process priority and Efficiency mode ([#558](https://github.com/juliopolycarpo/syspilot/pull/558))
- **processes:** Correct priority and EcoQoS drift on process events ([#561](https://github.com/juliopolycarpo/syspilot/pull/561))

### Fixes

- **ui:** Title time and language and memory management history lines ([#532](https://github.com/juliopolycarpo/syspilot/pull/532))
- **svc:** Watch the key MMAgent writes, not PrefetchParameters ([#535](https://github.com/juliopolycarpo/syspilot/pull/535))
- **svc:** Say what MMAgent changed, and stop retrying what Windows refuses ([#538](https://github.com/juliopolycarpo/syspilot/pull/538))
- **ui:** Disable MMAgent settings Windows won't change ([#539](https://github.com/juliopolycarpo/syspilot/pull/539))
- **build:** Pin the WiX Util extension during packaging ([#560](https://github.com/juliopolycarpo/syspilot/pull/560))
- **ci:** Bump install-action in release workflow

### Performance

- **svc:** Embed the built-in catalog as deflated postcard ([#525](https://github.com/juliopolycarpo/syspilot/pull/525))
- **svc:** Move console client commands out of the release service ([#557](https://github.com/juliopolycarpo/syspilot/pull/557))

### Documentation

- Document MMAgent decision, protocol and glossary ([#529](https://github.com/juliopolycarpo/syspilot/pull/529))
- Record the Superfetch key as decision 93 ([#536](https://github.com/juliopolycarpo/syspilot/pull/536))
- Record how refused MMAgent settings are handled ([#540](https://github.com/juliopolycarpo/syspilot/pull/540))
- Add an "Always use energy saver" recipe ([#541](https://github.com/juliopolycarpo/syspilot/pull/541))
- Record how required entries are kept as decision 95 ([#545](https://github.com/juliopolycarpo/syspilot/pull/545))
- Add screen saver, Alt+Tab and taskbar clock recipes ([#551](https://github.com/juliopolycarpo/syspilot/pull/551))

### Refactoring

- **proto:** Name the MMAgent history ID in the contract ([#531](https://github.com/juliopolycarpo/syspilot/pull/531))

### Tests

- **proto:** Keep the proper noun list sorted and in use ([#521](https://github.com/juliopolycarpo/syspilot/pull/521))
- **svc:** Cover the MMAgent runner and history, and free NoMmAgentRunner ([#533](https://github.com/juliopolycarpo/syspilot/pull/533))
- **svc:** Isolate the uninstall wait fixture from MSI app closure ([#563](https://github.com/juliopolycarpo/syspilot/pull/563))

## [0.6.0](https://github.com/juliopolycarpo/syspilot/compare/v0.5.0...v0.6.0) - 2026-12-05

### Features

- **text:** Add syspilot-text crate for UI localization ([#443](https://github.com/juliopolycarpo/syspilot/pull/443))
- **companion:** Translate update companion to Portuguese (Brazil) ([#444](https://github.com/juliopolycarpo/syspilot/pull/444))
- **text:** Add Brazilian Portuguese catalog translations ([#445](https://github.com/juliopolycarpo/syspilot/pull/445))
- **ui:** Add language preference, Windows auto-detection and core PT-BR UI ([#446](https://github.com/juliopolycarpo/syspilot/pull/446))
- **ui:** Translate Power and Time and language pages to Portuguese (Brazil) ([#447](https://github.com/juliopolycarpo/syspilot/pull/447))
- **ui:** Translate Sensors, Fans, Tuning, Custom actions and History pages to Portuguese (Brazil) ([#448](https://github.com/juliopolycarpo/syspilot/pull/448))
- Speak Spanish and French ([#459](https://github.com/juliopolycarpo/syspilot/pull/459))
- **installer:** Describe the service and shortcut in the user's language ([#461](https://github.com/juliopolycarpo/syspilot/pull/461))
- **proto:** Send why an entry doesn't apply as data ([#462](https://github.com/juliopolycarpo/syspilot/pull/462))
- **proto:** Send why an action failed as data ([#463](https://github.com/juliopolycarpo/syspilot/pull/463))
- **proto:** Send time and language problems as data ([#464](https://github.com/juliopolycarpo/syspilot/pull/464))
- **proto:** Send power problems as data ([#465](https://github.com/juliopolycarpo/syspilot/pull/465))
- **proto:** Send why a request was refused as data ([#467](https://github.com/juliopolycarpo/syspilot/pull/467))
- **proto:** Send why an update failed as data ([#468](https://github.com/juliopolycarpo/syspilot/pull/468))
- **proto:** Send the service's own problems as data ([#469](https://github.com/juliopolycarpo/syspilot/pull/469))
- **proto:** Send why hardware access is limited as data ([#470](https://github.com/juliopolycarpo/syspilot/pull/470))
- **ui:** Word sensor and device names in the app's language ([#471](https://github.com/juliopolycarpo/syspilot/pull/471))
- **proto:** Send why tuning values were refused as data ([#472](https://github.com/juliopolycarpo/syspilot/pull/472))
- **proto:** Send what the history's settings lines say as data ([#474](https://github.com/juliopolycarpo/syspilot/pull/474))
- **proto:** Send the power settings' history lines as data ([#476](https://github.com/juliopolycarpo/syspilot/pull/476))
- **proto:** Send the time and language history lines as data ([#477](https://github.com/juliopolycarpo/syspilot/pull/477))
- **proto:** Send the tuning history lines as data ([#478](https://github.com/juliopolycarpo/syspilot/pull/478))
- **proto:** Send fan channel problems as data ([#483](https://github.com/juliopolycarpo/syspilot/pull/483))

### Fixes

- **scripts:** Feed a program's input without a byte order mark ([#442](https://github.com/juliopolycarpo/syspilot/pull/442))
- **text:** Translate the side effects of catalog entries ([#450](https://github.com/juliopolycarpo/syspilot/pull/450))
- **companion:** Quote the button the update failure points to ([#454](https://github.com/juliopolycarpo/syspilot/pull/454))
- **ui:** Name languages, keyboards and time zones as Windows does ([#455](https://github.com/juliopolycarpo/syspilot/pull/455))
- **text:** Translate catalog section headings from the overlays ([#453](https://github.com/juliopolycarpo/syspilot/pull/453))
- **ui:** Correct singular counts and Portuguese wording ([#451](https://github.com/juliopolycarpo/syspilot/pull/451))
- **ui:** Write decimals with the regional format's separator ([#457](https://github.com/juliopolycarpo/syspilot/pull/457))
- **ui:** Say a Windows refusal once ([#466](https://github.com/juliopolycarpo/syspilot/pull/466))
- **ui:** Say a refused extra connection in the app's language ([#473](https://github.com/juliopolycarpo/syspilot/pull/473))
- **ui:** Say the same thing about held-back settings in every language ([#475](https://github.com/juliopolycarpo/syspilot/pull/475))
- **ui:** Lead a refusal in the service's own words in the app's language ([#481](https://github.com/juliopolycarpo/syspilot/pull/481))
- **ui:** Send the demo's history lines as the service does ([#479](https://github.com/juliopolycarpo/syspilot/pull/479))
- **ui:** Word the history's causes without a gendered pronoun ([#482](https://github.com/juliopolycarpo/syspilot/pull/482))
- **text:** Correct the shared Portuguese, Spanish and French wording ([#484](https://github.com/juliopolycarpo/syspilot/pull/484))
- **catalog:** Correct wording found in the language review ([#485](https://github.com/juliopolycarpo/syspilot/pull/485))
- **proto:** Word the command line's messages by the glossary ([#486](https://github.com/juliopolycarpo/syspilot/pull/486))
- **ui:** Correct the app's wording found in the language review ([#487](https://github.com/juliopolycarpo/syspilot/pull/487))
- **ui:** Correct the pages' wording found in the language review ([#488](https://github.com/juliopolycarpo/syspilot/pull/488))
- **ui:** Word a failure to start or open something in the app's language ([#490](https://github.com/juliopolycarpo/syspilot/pull/490))
- **ui:** Settle the last wording findings of the language review ([#491](https://github.com/juliopolycarpo/syspilot/pull/491))
- **catalog:** Correct the translations found in a per-entry review ([#492](https://github.com/juliopolycarpo/syspilot/pull/492))
- **ui:** Correct the app's translations found in a per-string review ([#493](https://github.com/juliopolycarpo/syspilot/pull/493))
- **text:** Keep French durations together and fix the Spanish footer ([#494](https://github.com/juliopolycarpo/syspilot/pull/494))
- **svc:** Word the history command's kinds as the app does ([#495](https://github.com/juliopolycarpo/syspilot/pull/495))
- **catalog:** Say "put back" in the power tweaks' details ([#496](https://github.com/juliopolycarpo/syspilot/pull/496))
- **ui:** Agree "1 of 3 tweaks ... is in place" and say "put back" ([#499](https://github.com/juliopolycarpo/syspilot/pull/499))
- **svc:** Use contractions in the command line's usage errors ([#500](https://github.com/juliopolycarpo/syspilot/pull/500))
- **ui:** Word one tweak not in place, and drop "them" from history ([#501](https://github.com/juliopolycarpo/syspilot/pull/501))
- **proto:** Drop "them" from the command line's history cause ([#502](https://github.com/juliopolycarpo/syspilot/pull/502))
- **svc:** Agree the command line's counts with their nouns ([#503](https://github.com/juliopolycarpo/syspilot/pull/503))
- **ui:** Name the attempt in a failed sync, and say "checked" ([#504](https://github.com/juliopolycarpo/syspilot/pull/504))
- **proto:** Name the attempt in a failed sync on the command line ([#505](https://github.com/juliopolycarpo/syspilot/pull/505))
- **svc:** Say settings were put back on uninstall only when they were ([#506](https://github.com/juliopolycarpo/syspilot/pull/506))
- **ui:** Say "unchecking" the check box, and fix Spanish BIOS wording ([#508](https://github.com/juliopolycarpo/syspilot/pull/508))
- **proto:** Say "unchecking" Keep these settings on the command line ([#509](https://github.com/juliopolycarpo/syspilot/pull/509))
- **svc:** Say "can't check" in the list command, as the app does ([#510](https://github.com/juliopolycarpo/syspilot/pull/510))
- **ui:** Count only tweaks on Home, and fix es and fr time setting names ([#512](https://github.com/juliopolycarpo/syspilot/pull/512))
- **svc:** Say what uninstall puts back, and "can't check" for a check ([#513](https://github.com/juliopolycarpo/syspilot/pull/513))

### Documentation

- Describe the syspilot-text crate where the crates are listed ([#456](https://github.com/juliopolycarpo/syspilot/pull/456))
- **readme:** Make the README a short first read ([#460](https://github.com/juliopolycarpo/syspilot/pull/460))
- Correct README and user guide claims found in the review ([#489](https://github.com/juliopolycarpo/syspilot/pull/489))
- Stop README promising that every change can be undone ([#497](https://github.com/juliopolycarpo/syspilot/pull/497))
- Say where to run syspilot and syspilot-svc from ([#498](https://github.com/juliopolycarpo/syspilot/pull/498))
- Say a check box is "checked", not "ticked" ([#507](https://github.com/juliopolycarpo/syspilot/pull/507))
- Say what uninstalling puts back ([#511](https://github.com/juliopolycarpo/syspilot/pull/511))

### Refactoring

- **text:** Name each language's string at the call site ([#449](https://github.com/juliopolycarpo/syspilot/pull/449))
- **ui:** Look power setting text up per language ([#452](https://github.com/juliopolycarpo/syspilot/pull/452))

## [0.5.0](https://github.com/juliopolycarpo/syspilot/compare/v0.4.0...v0.5.0) - 2026-12-03

### Features

- **catalog:** Add Cortana, Copilot, Recall removal, Remote Desktop and PowerShell entries ([#83](https://github.com/juliopolycarpo/syspilot/pull/83))
- **catalog:** Add active hours and ask-before-download for Windows Update ([#87](https://github.com/juliopolycarpo/syspilot/pull/87))
- **catalog:** Add CEIP, application telemetry and inventory entries ([#88](https://github.com/juliopolycarpo/syspilot/pull/88))
- **catalog:** Add AutoPlay entries next to AutoRun ([#89](https://github.com/juliopolycarpo/syspilot/pull/89))
- **catalog:** Add an entry that stops the controller opening Game Bar ([#90](https://github.com/juliopolycarpo/syspilot/pull/90))
- Add a Power page for plans, sleep, hibernation and fast startup ([#92](https://github.com/juliopolycarpo/syspilot/pull/92))
- Record what the power settings do on their own in the history ([#98](https://github.com/juliopolycarpo/syspilot/pull/98))
- Record what the tuning does on its own in the history ([#101](https://github.com/juliopolycarpo/syspilot/pull/101))
- Add a Microsoft Edge page ([#118](https://github.com/juliopolycarpo/syspilot/pull/118))
- Add a Time and language page that keeps the user's settings ([#122](https://github.com/juliopolycarpo/syspilot/pull/122))
- **ui:** Confirm with Enter and cancel with Escape in text boxes ([#334](https://github.com/juliopolycarpo/syspilot/pull/334))
- **ui:** Keep the preferences of the user signed in to the session ([#357](https://github.com/juliopolycarpo/syspilot/pull/357))

### Fixes

- **package:** Write the .sha256 file with LF so sha256sum -c accepts it ([#77](https://github.com/juliopolycarpo/syspilot/pull/77))
- **ui:** Settle the user-facing wording before translating it ([#80](https://github.com/juliopolycarpo/syspilot/pull/80))
- Count custom action names in characters and refuse long ones in the form ([#82](https://github.com/juliopolycarpo/syspilot/pull/82))
- **catalog:** Say only what the cited pages state ([#85](https://github.com/juliopolycarpo/syspilot/pull/85))
- **catalog:** Say that update-no-auto-restart may not apply on Windows 11 ([#86](https://github.com/juliopolycarpo/syspilot/pull/86))
- Name history lines about SysPilot itself ([#100](https://github.com/juliopolycarpo/syspilot/pull/100))
- **ui:** Add no full stop after a Windows error code ([#111](https://github.com/juliopolycarpo/syspilot/pull/111))
- **ui:** Put a row's wide control under its text in a narrow window ([#96](https://github.com/juliopolycarpo/syspilot/pull/96))
- **ui:** List tuning devices that need attention on Home ([#109](https://github.com/juliopolycarpo/syspilot/pull/109))
- Show hibernation and fast startup as unknown when they can't be read ([#103](https://github.com/juliopolycarpo/syspilot/pull/103))
- Name every power failure, a line each ([#105](https://github.com/juliopolycarpo/syspilot/pull/105))
- **engine:** Keep power tweaks in every plan, not the active one ([#95](https://github.com/juliopolycarpo/syspilot/pull/95))
- **svc:** Address the review of the tuning history ([#117](https://github.com/juliopolycarpo/syspilot/pull/117))
- **svc:** Undo a language change whose profile couldn't be saved ([#123](https://github.com/juliopolycarpo/syspilot/pull/123))
- **svc:** Never save a profile the next start would refuse ([#126](https://github.com/juliopolycarpo/syspilot/pull/126))
- **svc:** Refuse a new account's language change at 64 kept accounts ([#134](https://github.com/juliopolycarpo/syspilot/pull/134))
- **svc:** Don't migrate a profile into enabling one ID twice ([#130](https://github.com/juliopolycarpo/syspilot/pull/130))
- **engine:** List the power plans until two walks agree ([#140](https://github.com/juliopolycarpo/syspilot/pull/140))
- **engine:** Stop a contested unit's timer loop and two wrong reverts ([#142](https://github.com/juliopolycarpo/syspilot/pull/142))
- **xtask:** Bound the module download and clean up unfinished and unpinned files ([#148](https://github.com/juliopolycarpo/syspilot/pull/148))
- **scripts:** Fix capture paths, window waits and PawnIO packaging ([#143](https://github.com/juliopolycarpo/syspilot/pull/143))
- **proto:** Order the sensor seqlock and trim proto's handle, frame and test code ([#145](https://github.com/juliopolycarpo/syspilot/pull/145))
- **companion:** Keep the task dialog's strings alive and draw again after a lost device ([#149](https://github.com/juliopolycarpo/syspilot/pull/149))
- **svc:** Refuse a linked data directory and close four power and tuning issues ([#150](https://github.com/juliopolycarpo/syspilot/pull/150))
- **hw:** Say what a Radeon apply had written when it fails part way ([#156](https://github.com/juliopolycarpo/syspilot/pull/156))
- **engine:** Keep a copied power plan's tweak out of its original and document command jobs ([#159](https://github.com/juliopolycarpo/syspilot/pull/159))
- **update:** Start Windows Installer without the updater's own pipes ([#162](https://github.com/juliopolycarpo/syspilot/pull/162))
- **hw:** Report an unusable Radeon driver library and refuse oversized state lists ([#160](https://github.com/juliopolycarpo/syspilot/pull/160))
- **scripts:** Check a draft's package against its tag before signing it ([#163](https://github.com/juliopolycarpo/syspilot/pull/163))
- **svc:** Delete user preferences through a checked handle and drop duplicate checks ([#166](https://github.com/juliopolycarpo/syspilot/pull/166))
- **svc:** Close silent pipe connections and drop the look poll ([#165](https://github.com/juliopolycarpo/syspilot/pull/165))
- **svc:** Keep what the tuning told across a restart ([#164](https://github.com/juliopolycarpo/syspilot/pull/164))
- **svc:** Let one account hold at most half of the pipe's connections ([#168](https://github.com/juliopolycarpo/syspilot/pull/168))
- **ui:** Start the update companion only from a folder the app has secured ([#167](https://github.com/juliopolycarpo/syspilot/pull/167))
- **svc:** End a sensor worker nobody wants any more ([#172](https://github.com/juliopolycarpo/syspilot/pull/172))
- **hw:** Refuse a Radeon level count the driver's buffer can't hold ([#170](https://github.com/juliopolycarpo/syspilot/pull/170))
- **companion:** Fix the window's state after an early end and a lost capture ([#171](https://github.com/juliopolycarpo/syspilot/pull/171))
- **sensors:** Step the hub as many seconds as a self-step stands for ([#173](https://github.com/juliopolycarpo/syspilot/pull/173))
- **update:** Refuse a signature with more than two padding characters ([#174](https://github.com/juliopolycarpo/syspilot/pull/174))
- **engine:** Tell a deleted power plan from a setting it doesn't have ([#175](https://github.com/juliopolycarpo/syspilot/pull/175))
- **ui:** Keep what the user chose when requests overlap or are refused ([#176](https://github.com/juliopolycarpo/syspilot/pull/176))
- **svc:** Don't keep a restarted sensor worker whose first sample is late ([#178](https://github.com/juliopolycarpo/syspilot/pull/178))
- **hw:** Correct four readings at their edges ([#179](https://github.com/juliopolycarpo/syspilot/pull/179))
- **hw:** Keep system info right at its edges ([#181](https://github.com/juliopolycarpo/syspilot/pull/181))
- **ui:** Keep the preferences that can be read when one can't ([#182](https://github.com/juliopolycarpo/syspilot/pull/182))
- **svc:** Finish a removal whose data is held open, and report a file that can't be read ([#183](https://github.com/juliopolycarpo/syspilot/pull/183))
- **installer:** Keep an older install's data when the first package install fails ([#185](https://github.com/juliopolycarpo/syspilot/pull/185))
- **proto:** Refuse fan curves and outputs the fan engine can't follow ([#186](https://github.com/juliopolycarpo/syspilot/pull/186))
- **svc:** Show a fan record the board doesn't explain ([#187](https://github.com/juliopolycarpo/syspilot/pull/187))
- **hw:** Keep trying to hand a fan back when the first attempt fails ([#184](https://github.com/juliopolycarpo/syspilot/pull/184))
- **hw:** Make a fan's safety writes when another program won't release the bus ([#192](https://github.com/juliopolycarpo/syspilot/pull/192))
- **hw:** Size the processor buffer for the group as it is now ([#199](https://github.com/juliopolycarpo/syspilot/pull/199))
- **engine:** Run a per-user command as the user it is evaluated for ([#197](https://github.com/juliopolycarpo/syspilot/pull/197))
- **engine:** Leave a per-user unit alone while its user is signed out ([#209](https://github.com/juliopolycarpo/syspilot/pull/209))
- **resource:** Write a description outside ASCII as it was given ([#217](https://github.com/juliopolycarpo/syspilot/pull/217))
- **scripts:** Check the tag before deleting its folder ([#221](https://github.com/juliopolycarpo/syspilot/pull/221))
- **ui:** Keep the logging interval being set when another request is refused ([#220](https://github.com/juliopolycarpo/syspilot/pull/220))
- **hw:** Refuse a wide port value and report the package register's error ([#223](https://github.com/juliopolycarpo/syspilot/pull/223))
- **engine:** Don't end an error that states its own failure with "failed" ([#224](https://github.com/juliopolycarpo/syspilot/pull/224))
- **hw:** Read IT87 temperatures 4 to 6 from their own registers ([#219](https://github.com/juliopolycarpo/syspilot/pull/219))
- **svc:** Say why the service stopped right after starting ([#227](https://github.com/juliopolycarpo/syspilot/pull/227))
- **hw:** Scale IT87 voltages as the reference driver does ([#225](https://github.com/juliopolycarpo/syspilot/pull/225))
- **hw:** Keep a fan thread from retaking control after the panic hand-back ([#228](https://github.com/juliopolycarpo/syspilot/pull/228))
- **catalog:** Use contractions and the glossary's words in the summaries ([#232](https://github.com/juliopolycarpo/syspilot/pull/232))
- **ui:** Use contractions and "tries again" as the glossary says ([#233](https://github.com/juliopolycarpo/syspilot/pull/233))
- **resource:** Check the string the system reports lies inside the version block ([#234](https://github.com/juliopolycarpo/syspilot/pull/234))
- **ui:** Use contractions in two messages about starting the service ([#238](https://github.com/juliopolycarpo/syspilot/pull/238))
- **ui:** Don't send a request again while the first one is on its way ([#240](https://github.com/juliopolycarpo/syspilot/pull/240))
- **companion:** Fall back to the task dialog when the thread can't be a single-threaded apartment ([#241](https://github.com/juliopolycarpo/syspilot/pull/241))
- **ui:** Use the glossary's words on four pages ([#243](https://github.com/juliopolycarpo/syspilot/pull/243))
- **ui:** Let the custom action key box and the home tiles use the width they have ([#245](https://github.com/juliopolycarpo/syspilot/pull/245))
- **installer:** End programs that outlive the uninstall wait ([#250](https://github.com/juliopolycarpo/syspilot/pull/250))
- **ui:** Stop the demo's Tuning page from freezing the window at full CPU ([#257](https://github.com/juliopolycarpo/syspilot/pull/257))
- **ui:** Keep the Sensors rows and the window usable at narrow widths ([#261](https://github.com/juliopolycarpo/syspilot/pull/261))
- **scripts:** Write the no-window dump with MiniDumpWriteDump ([#262](https://github.com/juliopolycarpo/syspilot/pull/262))
- **ui:** Fit the custom form, the folded Sensors rows and the Home tiles ([#263](https://github.com/juliopolycarpo/syspilot/pull/263))
- **scripts:** Exit 0 on a passing script test, and resolve relative paths ([#267](https://github.com/juliopolycarpo/syspilot/pull/267))
- **svc:** Uninstall waits until the programs it ends have exited ([#270](https://github.com/juliopolycarpo/syspilot/pull/270))
- **svc:** Uninstall waits until a program that exits on its own has exited ([#271](https://github.com/juliopolycarpo/syspilot/pull/271))
- **hw:** Hold a fan after a failed restore and drop originals saved in an earlier boot ([#276](https://github.com/juliopolycarpo/syspilot/pull/276))
- **hw:** Hold a fan after the drop's restore fails on the mode write ([#278](https://github.com/juliopolycarpo/syspilot/pull/278))
- **svc:** Let Windows unload a user's registry hive at sign-out ([#286](https://github.com/juliopolycarpo/syspilot/pull/286))
- **engine:** Keep saved originals when they can't be saved or read ([#287](https://github.com/juliopolycarpo/syspilot/pull/287))
- **svc:** End an updater job that outlasts its time limit so updates can run again ([#289](https://github.com/juliopolycarpo/syspilot/pull/289))
- **engine:** Restore interval deadlines at start and stop States running command checks ([#291](https://github.com/juliopolycarpo/syspilot/pull/291))
- **svc:** Stop one account's silent pipe connections from filling every slot ([#290](https://github.com/juliopolycarpo/syspilot/pull/290))
- **svc:** Look again at the units under a watch that was just armed ([#294](https://github.com/juliopolycarpo/syspilot/pull/294))
- **svc:** Keep a profile or history that can't be read instead of replacing it ([#296](https://github.com/juliopolycarpo/syspilot/pull/296))
- **svc:** Look at what the power and region keepers keep when their watches are armed ([#298](https://github.com/juliopolycarpo/syspilot/pull/298))
- **svc:** Keep the tuning hold when the profile is read late ([#299](https://github.com/juliopolycarpo/syspilot/pull/299))
- **svc:** Put back a language setting changed while the user's job ran ([#300](https://github.com/juliopolycarpo/syspilot/pull/300))
- **companion:** Stop waiting for a stuck watch when no window can be shown ([#303](https://github.com/juliopolycarpo/syspilot/pull/303))
- **hw:** Report a Radeon library the loader refuses instead of reading it as no driver ([#305](https://github.com/juliopolycarpo/syspilot/pull/305))
- **proto:** End a call to a silent service as timed out ([#307](https://github.com/juliopolycarpo/syspilot/pull/307))
- **ui:** Give a request that runs a long custom command the time it needs ([#311](https://github.com/juliopolycarpo/syspilot/pull/311))
- **svc:** Free the seat of a connection whose client left mid-request ([#312](https://github.com/juliopolycarpo/syspilot/pull/312))
- **proto:** Make OwnedHandle::new unsafe to rule out a double close ([#313](https://github.com/juliopolycarpo/syspilot/pull/313))
- **hw:** Tell a Fast Startup boot or a resume from hibernation from the boot before ([#323](https://github.com/juliopolycarpo/syspilot/pull/323))
- **ui:** Open deleting dialogs on Cancel and stretch the folded Sensors group ([#330](https://github.com/juliopolycarpo/syspilot/pull/330))
- **ui:** Call a setting that something keeps changing "Keeps changing" ([#332](https://github.com/juliopolycarpo/syspilot/pull/332))
- **engine:** Refuse two entries that set one value to different data ([#333](https://github.com/juliopolycarpo/syspilot/pull/333))
- **engine:** Hold a refused service Start value or start type instead of reverting it ([#336](https://github.com/juliopolycarpo/syspilot/pull/336))
- **ui:** Keep readings of another sensor set off the sensor rows ([#340](https://github.com/juliopolycarpo/syspilot/pull/340))
- **svc:** Stop the process when a pipe thread can't end impersonation ([#341](https://github.com/juliopolycarpo/syspilot/pull/341))
- **ui:** Watch the main window once it exists ([#343](https://github.com/juliopolycarpo/syspilot/pull/343))
- **ui:** Name why ShellExecute failed and share the process token open ([#342](https://github.com/juliopolycarpo/syspilot/pull/342))
- **hw:** Report a failed affinity restore and confirm the processor after pinning ([#344](https://github.com/juliopolycarpo/syspilot/pull/344))
- **update:** Refuse signers-file options the updater doesn't enforce ([#349](https://github.com/juliopolycarpo/syspilot/pull/349))
- **companion:** Retry undrawn frames and probe the installer without locking it ([#351](https://github.com/juliopolycarpo/syspilot/pull/351))
- **ui:** Don't claim all clear on Home or blank Settings while the hardware loads ([#353](https://github.com/juliopolycarpo/syspilot/pull/353))
- **ui:** Open the preferences folders and file only inside the held folders ([#359](https://github.com/juliopolycarpo/syspilot/pull/359))
- **proto:** Refuse a missing owner and an account that isn't a user ([#360](https://github.com/juliopolycarpo/syspilot/pull/360))
- **ui:** Check a profile folder's volume before its owner ([#361](https://github.com/juliopolycarpo/syspilot/pull/361))
- **scripts:** Close the findings of a scripts review ([#362](https://github.com/juliopolycarpo/syspilot/pull/362))
- **scripts:** Find the built package with -LiteralPath in test-package ([#364](https://github.com/juliopolycarpo/syspilot/pull/364))
- **svc:** Sample at the log interval when only the logger reads ([#365](https://github.com/juliopolycarpo/syspilot/pull/365))
- **engine:** Bound registry reads and keep a command's processes in its job ([#368](https://github.com/juliopolycarpo/syspilot/pull/368))
- **svc:** Never truncate an older sensor log and remove a failed save's temp file ([#369](https://github.com/juliopolycarpo/syspilot/pull/369))
- **proto:** Tie security attributes to their descriptor ([#370](https://github.com/juliopolycarpo/syspilot/pull/370))
- **svc:** Hide what a daily look finds after updates are turned off ([#372](https://github.com/juliopolycarpo/syspilot/pull/372))
- **companion:** Keep one live reference to the progress state in the dialog callback ([#374](https://github.com/juliopolycarpo/syspilot/pull/374))
- **engine:** Make ScHandle::new unsafe and size the plan name read by its buffer ([#376](https://github.com/juliopolycarpo/syspilot/pull/376))
- **ui:** Refuse a null access list for the companion's folder ([#377](https://github.com/juliopolycarpo/syspilot/pull/377))
- **hw:** Read back only the performance levels ADL counted ([#379](https://github.com/juliopolycarpo/syspilot/pull/379))
- **update:** Clear old downloads the same way in the service and the updater ([#378](https://github.com/juliopolycarpo/syspilot/pull/378))
- **ui:** Name each device's tuning buttons after it ([#381](https://github.com/juliopolycarpo/syspilot/pull/381))
- **ui:** Keep history rows when the oldest drops out and name per-row buttons ([#386](https://github.com/juliopolycarpo/syspilot/pull/386))
- **svc:** Look at a device again after resetting it failed ([#384](https://github.com/juliopolycarpo/syspilot/pull/384))
- **update:** Install the bytes that were verified ([#385](https://github.com/juliopolycarpo/syspilot/pull/385))
- **ui:** Use the glossary's fail-safe words and fold every letter's case in plan names ([#389](https://github.com/juliopolycarpo/syspilot/pull/389))
- **scripts:** Pass the test package's paths literally ([#391](https://github.com/juliopolycarpo/syspilot/pull/391))
- **svc:** Keep a replacement sensors worker whose sensor list changed ([#392](https://github.com/juliopolycarpo/syspilot/pull/392))
- **hw:** Put bank 0 back after a bank switch that failed partway ([#394](https://github.com/juliopolycarpo/syspilot/pull/394))
- **ui:** Open the dialog for a weakening tweak on Cancel ([#397](https://github.com/juliopolycarpo/syspilot/pull/397))
- **hw:** Report a failed return to SPD page 0, and tighten the cross-thread counter test ([#398](https://github.com/juliopolycarpo/syspilot/pull/398))
- **engine:** Keep the original when an apply fails after it changed something ([#399](https://github.com/juliopolycarpo/syspilot/pull/399))
- **engine:** Expand a user command's variables from the user's environment ([#402](https://github.com/juliopolycarpo/syspilot/pull/402))
- **svc:** Hold identical cards' tuning after their buses change and ask first ([#401](https://github.com/juliopolycarpo/syspilot/pull/401))
- **svc:** Hold the first update check for a profile read on Apply again, and undo a failed time zone change ([#405](https://github.com/juliopolycarpo/syspilot/pull/405))
- **hw:** Stop rewriting a released fan's registers while its record can't be cleared ([#406](https://github.com/juliopolycarpo/syspilot/pull/406))
- **hw:** Read the rails the Linux drivers double at their full voltage ([#407](https://github.com/juliopolycarpo/syspilot/pull/407))
- **hw:** Double in3 on every ITE chip whose AVCC can sit on VIN3 ([#409](https://github.com/juliopolycarpo/syspilot/pull/409))
- **companion:** Keep screen reader calls on the window's thread ([#410](https://github.com/juliopolycarpo/syspilot/pull/410))
- **proto:** Adopt a sensor section a reader kept alive across a service restart ([#411](https://github.com/juliopolycarpo/syspilot/pull/411))
- **ui:** Wait for a language or plan edit's answer before taking the next ([#412](https://github.com/juliopolycarpo/syspilot/pull/412))
- **svc:** End a stuck sensors worker with the service and start no tuner over a live one ([#413](https://github.com/juliopolycarpo/syspilot/pull/413))
- **svc:** Blame no other tool for a save made during an apply ([#414](https://github.com/juliopolycarpo/syspilot/pull/414))
- **svc:** Keep an Install now failure that ends a look updates were turned off during ([#415](https://github.com/juliopolycarpo/syspilot/pull/415))
- **scripts:** Handle brackets and parentheses in paths and say why a release check failed ([#420](https://github.com/juliopolycarpo/syspilot/pull/420))
- **ui:** Keep a window watch's state alive while its callback runs ([#422](https://github.com/juliopolycarpo/syspilot/pull/422))
- **hw:** Read per-core registers from pinned threads and disk health off the sample thread ([#429](https://github.com/juliopolycarpo/syspilot/pull/429))
- **hw:** Blank drive health that a hung read leaves stale ([#430](https://github.com/juliopolycarpo/syspilot/pull/430))
- **hw:** Select an SPD page only when a DDR4 module is present ([#431](https://github.com/juliopolycarpo/syspilot/pull/431))
- **scripts:** Make the workflow permission check fail when it should ([#434](https://github.com/juliopolycarpo/syspilot/pull/434))
- **scripts:** Run every script test in CI and test the paths left untested ([#439](https://github.com/juliopolycarpo/syspilot/pull/439))

### Performance

- **pawnio:** Encode execute input into a stack buffer ([#141](https://github.com/juliopolycarpo/syspilot/pull/141))
- **sensors:** Cut copies and per-step allocations in the worker ([#146](https://github.com/juliopolycarpo/syspilot/pull/146))
- **hw:** Cheaper sensor sampling and probing, with the same readings ([#151](https://github.com/juliopolycarpo/syspilot/pull/151))
- **ui:** Do less work per draw, per reload and at start ([#154](https://github.com/juliopolycarpo/syspilot/pull/154))
- **ui:** Don't redraw sensor pages while the window is minimised ([#249](https://github.com/juliopolycarpo/syspilot/pull/249))
- **ui:** Ask for readings while the first load runs ([#254](https://github.com/juliopolycarpo/syspilot/pull/254))
- **ui:** Don't redraw sensor pages while the session is locked ([#256](https://github.com/juliopolycarpo/syspilot/pull/256))
- **svc:** Build the TOML parser for size ([#292](https://github.com/juliopolycarpo/syspilot/pull/292))
- **hw:** Read the sensor counters through the v2 counter API, not PDH ([#317](https://github.com/juliopolycarpo/syspilot/pull/317))
- **engine:** Stop rescanning on every reconcile for a held unit ([#338](https://github.com/juliopolycarpo/syspilot/pull/338))
- **ui:** Show the first screen without waiting for the sensor worker ([#352](https://github.com/juliopolycarpo/syspilot/pull/352))
- **ui:** Keep the readings expander's callback from draw to draw ([#367](https://github.com/juliopolycarpo/syspilot/pull/367))
- **svc:** Skip work the loop repeats on every event ([#380](https://github.com/juliopolycarpo/syspilot/pull/380))
- **svc:** Win back size headroom under the 1.5 MB budget ([#403](https://github.com/juliopolycarpo/syspilot/pull/403))

### Documentation

- **catalog:** Say that the catalog doesn't uninstall apps ([#84](https://github.com/juliopolycarpo/syspilot/pull/84))
- Add custom action recipes for settings the catalog leaves out ([#91](https://github.com/juliopolycarpo/syspilot/pull/91))
- Say which tests need an elevated terminal ([#121](https://github.com/juliopolycarpo/syspilot/pull/121))
- Add AGENTS.md and shared Claude Code instructions ([#120](https://github.com/juliopolycarpo/syspilot/pull/120))
- Say which build the service's size budget is measured on ([#188](https://github.com/juliopolycarpo/syspilot/pull/188))
- Bring eight statements back in line with the code ([#190](https://github.com/juliopolycarpo/syspilot/pull/190))
- Bring five statements in line with the code ([#230](https://github.com/juliopolycarpo/syspilot/pull/230))
- List the region requests and the limits the protocol page left out ([#231](https://github.com/juliopolycarpo/syspilot/pull/231))
- Record the app's start and rest figures and the worker's size ([#235](https://github.com/juliopolycarpo/syspilot/pull/235))
- Attribute the app's processor time at rest ([#246](https://github.com/juliopolycarpo/syspilot/pull/246))
- Record two more attempts on the app's processor time at rest ([#247](https://github.com/juliopolycarpo/syspilot/pull/247))
- Attribute the app's start-up time ([#252](https://github.com/juliopolycarpo/syspilot/pull/252))
- Record why the clock's counter stays in the probe ([#264](https://github.com/juliopolycarpo/syspilot/pull/264))
- Record the app's memory over time ([#272](https://github.com/juliopolycarpo/syspilot/pull/272))
- Add the app's memory and processor use for every page ([#354](https://github.com/juliopolycarpo/syspilot/pull/354))
- List the duplicate syn among the known cargo tree -d entries ([#363](https://github.com/juliopolycarpo/syspilot/pull/363))
- **tune:** Say when the service starts counting ([#375](https://github.com/juliopolycarpo/syspilot/pull/375))
- **overhead:** Record the app's memory over thousands of page switches ([#388](https://github.com/juliopolycarpo/syspilot/pull/388))
- **overhead:** Record start-up again and what the processor does in it ([#396](https://github.com/juliopolycarpo/syspilot/pull/396))
- **overhead:** Record the app measured again at 11b2e09 ([#426](https://github.com/juliopolycarpo/syspilot/pull/426))
- **fans:** Record a frozen plausible reading as a fail-safe limit ([#432](https://github.com/juliopolycarpo/syspilot/pull/432))

### Refactoring

- Drop clones of values that are not used again ([#158](https://github.com/juliopolycarpo/syspilot/pull/158))
- **companion:** Send task dialog messages through typed helpers ([#161](https://github.com/juliopolycarpo/syspilot/pull/161))
- Share the registry readers, the download leftover rule and the service handle ([#177](https://github.com/juliopolycarpo/syspilot/pull/177))
- **engine:** Simplify four spots in the enforcer ([#193](https://github.com/juliopolycarpo/syspilot/pull/193))
- **svc:** Remove repeated closures and loops in the command line, core and tuning ([#194](https://github.com/juliopolycarpo/syspilot/pull/194))
- **ui:** Simplify lookups and layouts in the model ([#198](https://github.com/juliopolycarpo/syspilot/pull/198))
- **proto:** Share the field error and the rules written twice ([#200](https://github.com/juliopolycarpo/syspilot/pull/200))
- **hw:** Build the Radeon controls from a table ([#201](https://github.com/juliopolycarpo/syspilot/pull/201))
- **svc:** Share the power restore steps ([#202](https://github.com/juliopolycarpo/syspilot/pull/202))
- **ui:** Name the page padding and the tone colours once ([#203](https://github.com/juliopolycarpo/syspilot/pull/203))
- **pawnio:** Hold the device in an owned handle ([#204](https://github.com/juliopolycarpo/syspilot/pull/204))
- **update:** Build the signed data in one place ([#205](https://github.com/juliopolycarpo/syspilot/pull/205))
- **proto:** Decode a NUL-terminated wide buffer in one place ([#206](https://github.com/juliopolycarpo/syspilot/pull/206))
- **ui:** Do less per render on the Tweaks and Sensors pages ([#207](https://github.com/juliopolycarpo/syspilot/pull/207))
- **hw:** Stop allocating per sample for drive roots and health queries ([#212](https://github.com/juliopolycarpo/syspilot/pull/212))
- **companion:** Remove repeated fakes and an unsafe call ([#211](https://github.com/juliopolycarpo/syspilot/pull/211))
- **engine:** Use the existing constructors in the Win32 backends ([#216](https://github.com/juliopolycarpo/syspilot/pull/216))
- **svc:** Remove repeated helpers and per-sample allocations ([#215](https://github.com/juliopolycarpo/syspilot/pull/215))
- **proto:** Read the last error and free local memory through safe helpers ([#236](https://github.com/juliopolycarpo/syspilot/pull/236))
- **companion:** Call the window through one safe handle type ([#237](https://github.com/juliopolycarpo/syspilot/pull/237))
- **svc:** Tie the handshake watch to the pipe it cancels ([#242](https://github.com/juliopolycarpo/syspilot/pull/242))
- **proto:** Give a section opened for reading a type that can't be written ([#244](https://github.com/juliopolycarpo/syspilot/pull/244))
- **pawnio:** Open the device with std::fs and read the version whole ([#308](https://github.com/juliopolycarpo/syspilot/pull/308))
- **proto:** Read the Windows build and high contrast in one place ([#382](https://github.com/juliopolycarpo/syspilot/pull/382))
- **ui:** Keep page callbacks and choice lists across draws ([#421](https://github.com/juliopolycarpo/syspilot/pull/421))
- **hw:** Read processor counts and performance data through safe helpers ([#424](https://github.com/juliopolycarpo/syspilot/pull/424))
- **engine:** Replace hand-written unsafe calls with safe helpers ([#425](https://github.com/juliopolycarpo/syspilot/pull/425))
- **companion:** Route repeated window calls through WindowHandle ([#427](https://github.com/juliopolycarpo/syspilot/pull/427))
- **hw:** Call ADL's per-adapter functions through one safe method ([#428](https://github.com/juliopolycarpo/syspilot/pull/428))

### Tests

- **proto:** Have the torn-sample writer wait for the reader ([#127](https://github.com/juliopolycarpo/syspilot/pull/127))
- **engine:** Run the power plan tests one at a time under nextest ([#137](https://github.com/juliopolycarpo/syspilot/pull/137))
- **update:** Assert the exact error where tests matched a fragment ([#147](https://github.com/juliopolycarpo/syspilot/pull/147))
- **svc:** Give the worker tests a short sample timeout ([#189](https://github.com/juliopolycarpo/syspilot/pull/189))
- **hw:** Compare the per-group processor call with the plain one ([#196](https://github.com/juliopolycarpo/syspilot/pull/196))
- **sensors:** Assert the exact error and text ([#208](https://github.com/juliopolycarpo/syspilot/pull/208))
- **xtask:** Assert the whole message ([#213](https://github.com/juliopolycarpo/syspilot/pull/213))
- **engine:** Assert exact values in the enforcer tests ([#218](https://github.com/juliopolycarpo/syspilot/pull/218))
- **svc:** Assert whole messages in the core and command-line tests ([#222](https://github.com/juliopolycarpo/syspilot/pull/222))
- **engine:** Remove the scratch keys the system tests leave behind ([#229](https://github.com/juliopolycarpo/syspilot/pull/229))
- **hw:** Keep one test's panic hand-back from halting another test's fan bus ([#239](https://github.com/juliopolycarpo/syspilot/pull/239))
- **scripts:** Record what the app was doing when it shows no window ([#253](https://github.com/juliopolycarpo/syspilot/pull/253))
- **svc:** Allow a short wait for a program exiting elsewhere ([#273](https://github.com/juliopolycarpo/syspilot/pull/273))
- **svc:** Ask the timed-out wait for its own program only ([#274](https://github.com/juliopolycarpo/syspilot/pull/274))
- **update:** Fail when the build's signer list doesn't parse ([#279](https://github.com/juliopolycarpo/syspilot/pull/279))
- Wait on signals and short periods, not fixed sleeps and polls ([#316](https://github.com/juliopolycarpo/syspilot/pull/316))
- Fix two flaky timing tests (ping wait, waited-for program) ([#321](https://github.com/juliopolycarpo/syspilot/pull/321))
- **svc:** Play the time of the process wait on the table's fake clock ([#322](https://github.com/juliopolycarpo/syspilot/pull/322))
- **svc:** Make the uninstall wait test strict and assert exact values ([#345](https://github.com/juliopolycarpo/syspilot/pull/345))
- **hw:** Assert exact errors and values instead of is_err and is_some ([#346](https://github.com/juliopolycarpo/syspilot/pull/346))
- Assert exact results in proto, engine, ui, companion and pawnio ([#355](https://github.com/juliopolycarpo/syspilot/pull/355))
- Assert exact results in hw and svc ([#356](https://github.com/juliopolycarpo/syspilot/pull/356))
- **scripts:** Give the app 120 s to show its window in test-package ([#366](https://github.com/juliopolycarpo/syspilot/pull/366))
- **ui:** Compare the demo states without their drift times ([#373](https://github.com/juliopolycarpo/syspilot/pull/373))
- **hw:** Cover the ADL calls with a fake function table ([#387](https://github.com/juliopolycarpo/syspilot/pull/387))
- **scripts:** Compare text with its case in Assert-Equal ([#393](https://github.com/juliopolycarpo/syspilot/pull/393))
- **proto:** Pin that a profile may start with a byte order mark ([#395](https://github.com/juliopolycarpo/syspilot/pull/395))
- **svc:** Make the host and fan session tests strict and bounded ([#416](https://github.com/juliopolycarpo/syspilot/pull/416))
- **svc:** Make the tuning and power tests say what they checked ([#417](https://github.com/juliopolycarpo/syspilot/pull/417))
- **svc:** Wait out a short grace in the killed-tuner tests ([#419](https://github.com/juliopolycarpo/syspilot/pull/419))
- **update:** Cover a package without a product version or with one too long ([#423](https://github.com/juliopolycarpo/syspilot/pull/423))
- **svc:** Require the closed-pipe error, not any read error ([#435](https://github.com/juliopolycarpo/syspilot/pull/435))
- **engine:** Say when the power setting test skips its write ([#436](https://github.com/juliopolycarpo/syspilot/pull/436))
- **proto:** Require the weakening-entry check to see an entry ([#438](https://github.com/juliopolycarpo/syspilot/pull/438))
- **hw:** Fail the tests that passed without checking anything ([#437](https://github.com/juliopolycarpo/syspilot/pull/437))

### Build and CI

- Bound the package test's msiexec runs and keep their logs on timeout ([#138](https://github.com/juliopolycarpo/syspilot/pull/138))
- Pin release actions, bound its package test and run the package job in parallel ([#144](https://github.com/juliopolycarpo/syspilot/pull/144))
- Give every commit on main a run of its own ([#155](https://github.com/juliopolycarpo/syspilot/pull/155))
- Bound the whole package test, not only its msiexec runs ([#169](https://github.com/juliopolycarpo/syspilot/pull/169))
- Build a release without a cache and pin every action ([#180](https://github.com/juliopolycarpo/syspilot/pull/180))
- **ui:** Drop a windows-sys feature the app no longer uses ([#191](https://github.com/juliopolycarpo/syspilot/pull/191))
- Give every executable a version resource ([#210](https://github.com/juliopolycarpo/syspilot/pull/210))
- **companion:** Drop a windows-sys feature nothing uses now ([#214](https://github.com/juliopolycarpo/syspilot/pull/214))
- Run the script tests in a job of their own ([#314](https://github.com/juliopolycarpo/syspilot/pull/314))
- Say what the threads wait for when the app shows no window ([#324](https://github.com/juliopolycarpo/syspilot/pull/324))
- Move the app to windows-reactor 0.101 ([#328](https://github.com/juliopolycarpo/syspilot/pull/328))
- Move windows-sys to 0.101 ([#329](https://github.com/juliopolycarpo/syspilot/pull/329))
- Test the PawnIO modules in the package job and speed up the package test ([#337](https://github.com/juliopolycarpo/syspilot/pull/337))
- Compile and test hw's SPD paging in the feature tier ([#347](https://github.com/juliopolycarpo/syspilot/pull/347))
- Install rust-analyzer with the pinned toolchain ([#350](https://github.com/juliopolycarpo/syspilot/pull/350))
- Give the release workflow's write token to the publish step alone ([#433](https://github.com/juliopolycarpo/syspilot/pull/433))

### Chores

- **deps:** Enable only the features each crate uses ([#266](https://github.com/juliopolycarpo/syspilot/pull/266))

## [0.4.0](https://github.com/juliopolycarpo/syspilot/compare/v0.3.0...v0.4.0) - 2026-11-27

### Features

- **ui:** Ask for administrator rights as the app starts ([#42](https://github.com/juliopolycarpo/syspilot/pull/42))
- **ui:** Polish controls, add sliders for numeric inputs, and improve visibility ([#41](https://github.com/juliopolycarpo/syspilot/pull/41))
- Follow an update in a companion window and reopen the app ([#70](https://github.com/juliopolycarpo/syspilot/pull/70))
- **companion:** Draw the update window with Mica in the app's theme ([#73](https://github.com/juliopolycarpo/syspilot/pull/73))

### Fixes

- **scripts:** Find the SysPilot window when running elevated ([#40](https://github.com/juliopolycarpo/syspilot/pull/40))
- **scripts:** Stop the package test from searching all of Program Files ([#44](https://github.com/juliopolycarpo/syspilot/pull/44))
- **scripts:** Clean up after a failed package test and wait for the app ([#47](https://github.com/juliopolycarpo/syspilot/pull/47))
- **svc:** Write the last answers before a stopping service exits ([#64](https://github.com/juliopolycarpo/syspilot/pull/64))
- **svc:** Write each subscriber's Stopping event before the service exits ([#66](https://github.com/juliopolycarpo/syspilot/pull/66))
- **installer:** Make the removal wait for the app and the service to exit ([#69](https://github.com/juliopolycarpo/syspilot/pull/69))

### Documentation

- **svc:** Name the test fakes without linking to them ([#49](https://github.com/juliopolycarpo/syspilot/pull/49))
- **tune:** Link TuneReport by its path ([#50](https://github.com/juliopolycarpo/syspilot/pull/50))
- **hw:** Fix the doc links rustdoc warns about ([#48](https://github.com/juliopolycarpo/syspilot/pull/48))
- Point the test commands at nextest and list the docs check ([#67](https://github.com/juliopolycarpo/syspilot/pull/67))

### Refactoring

- **pawnio:** Expect missing docs on the status codes, with a reason ([#51](https://github.com/juliopolycarpo/syspilot/pull/51))
- **sensors:** Expect the unread sample fields without fan control ([#52](https://github.com/juliopolycarpo/syspilot/pull/52))
- **svc:** One unsafe operation per block ([#55](https://github.com/juliopolycarpo/syspilot/pull/55))
- **sensors:** Do not unwrap in a test fake's write ([#56](https://github.com/juliopolycarpo/syspilot/pull/56))
- **engine:** One unsafe operation per block ([#57](https://github.com/juliopolycarpo/syspilot/pull/57))
- **proto:** One unsafe operation per block ([#58](https://github.com/juliopolycarpo/syspilot/pull/58))
- **ui:** One unsafe operation per block ([#59](https://github.com/juliopolycarpo/syspilot/pull/59))
- **hw:** One unsafe operation per block, and no unwrap in a Result ([#60](https://github.com/juliopolycarpo/syspilot/pull/60))

### Tests

- **svc:** End the stuck tuner's ping when its test is done ([#46](https://github.com/juliopolycarpo/syspilot/pull/46))

### Build and CI

- Generate the changelog with git-cliff ([#39](https://github.com/juliopolycarpo/syspilot/pull/39))
- Run the tests with nextest ([#45](https://github.com/juliopolycarpo/syspilot/pull/45))
- Tighten the workspace lints and check the docs ([#53](https://github.com/juliopolycarpo/syspilot/pull/53))
- Keep the package test's installer logs when it fails ([#62](https://github.com/juliopolycarpo/syspilot/pull/62))

## [0.3.0](https://github.com/juliopolycarpo/syspilot/compare/v0.2.2...v0.3.0) - 2026-11-26

### Features

- **proto:** Describe device tuning ([#21](https://github.com/juliopolycarpo/syspilot/pull/21))
- **hw:** Set Radeon tuning values through the driver ([#22](https://github.com/juliopolycarpo/syspilot/pull/22))
- **tune:** Add the tuner executable ([#23](https://github.com/juliopolycarpo/syspilot/pull/23))
- **svc:** Apply tuning settings and report them ([#24](https://github.com/juliopolycarpo/syspilot/pull/24))
- **ui:** Add a Tuning page ([#25](https://github.com/juliopolycarpo/syspilot/pull/25))

### Fixes

- **xtask:** Give each scratch directory a name of its own ([#16](https://github.com/juliopolycarpo/syspilot/pull/16))
- **package:** Reinstall WiX over a broken tool directory ([#29](https://github.com/juliopolycarpo/syspilot/pull/29))
- **hw:** Report a failed adapter query instead of no Radeon card ([#32](https://github.com/juliopolycarpo/syspilot/pull/32))

### Performance

- **svc:** Look at tuned devices again only for the Tuning page ([#31](https://github.com/juliopolycarpo/syspilot/pull/31))

### Documentation

- Describe tuning ([#26](https://github.com/juliopolycarpo/syspilot/pull/26))
- Say that only the Tuning page looks at the devices again ([#33](https://github.com/juliopolycarpo/syspilot/pull/33))
- Research a GeForce tuning backend ([#34](https://github.com/juliopolycarpo/syspilot/pull/34))
- Research processor tuning through the power plan ([#35](https://github.com/juliopolycarpo/syspilot/pull/35))
- Settle where the active power plan lives ([#36](https://github.com/juliopolycarpo/syspilot/pull/36))
- Say from which driver each NVML setter exists ([#37](https://github.com/juliopolycarpo/syspilot/pull/37))

### Build and CI

- Optimise proto and engine for size ([#14](https://github.com/juliopolycarpo/syspilot/pull/14))

## [0.2.2](https://github.com/juliopolycarpo/syspilot/compare/v0.2.1...v0.2.2) - 2026-11-24

### Fixes

- **ui:** Keep a tweak's details open once opened
- **ui:** Let the menu button open and close the navigation pane

## [0.2.1](https://github.com/juliopolycarpo/syspilot/compare/v0.2.0...v0.2.1) - 2026-11-24

### Fixes

- **update:** Remove the package once it is installed

### Build and CI

- Install and remove the package on every push

## [0.2.0](https://github.com/juliopolycarpo/syspilot/compare/v0.1.1...v0.2.0) - 2026-11-24

### Features

- Look for new releases and install them, by choice

### Build and CI

- **installer:** Ship a Windows Installer package
- **release:** Publish only the product package

## [0.1.1](https://github.com/juliopolycarpo/syspilot/compare/v0.1.0...v0.1.1) - 2026-11-24

### Features

- **catalog:** Add crash and storage health tweaks to reliability
- **catalog:** Add Start, search and lock screen tweaks to look and feel

### Fixes

- **ui:** Dim the hide button of a reading
- **ui:** Name all three colour choices in Settings
- **ui:** Say "Start the service" when the service is not running
- **fan:** Recover every channel the original store records
- **fan:** Restore from the panic hook without the controller lock
- **fan:** Keep one process-wide panic hook over a swappable slot
- **catalog:** Mark update-no-auto-restart as weakening
- **ui:** Keep a trend line's point count steady between buckets
- **package:** Keep cargo's lock files out of the release zip

### Performance

- **ui:** Slide charts instead of redrawing every segment
- **ui:** Draw trend lines from two-second averages
- **ui:** Draw trend lines from a fixed pool of sliding segments

### Reverted

- perf(ui): slide charts instead of redrawing every segment

### Documentation

- **readme:** Point at the 0.1.0 pre-release
- **readme:** Refresh the screenshots and show the Fans page
- **ui-review:** Record the contrast theme seen on screen
- Explain how to verify an unsigned release

## [0.1.0](https://github.com/juliopolycarpo/syspilot/releases/tag/v0.1.0) - 2026-11-23

### Features

- **proto:** Define the IPC contract
- **hw:** Add the sensor provider contract and the sampling hub
- **engine:** Add the enforcement state machine
- **engine:** Add the Win32 backends
- **proto:** Restrict the profile and history to administrators
- **engine:** Report the time to the next deadline and pending reverts
- **proto:** Let a security descriptor move between threads
- **svc:** Add the service, its installer and the command line
- **catalog:** Add the built-in tweak catalog
- **svc:** Embed the built-in tweak catalog
- **ui:** Start the app on windows-reactor
- **ui:** Build the app on the service's data
- **hw:** Add the CPU and memory providers
- **hw:** Add the GPU provider
- **hw:** Add the storage and volume providers
- **hw:** Add the network provider
- **hw:** Add the battery provider
- **hw:** Add the ACPI thermal zone provider
- **hw:** Parse the SMBIOS table
- **hw:** Split the firmware table reply from its header
- **hw:** Collect the system information
- **hw:** Print the system information in the sensors example
- **pawnio:** Wrap the PawnIO device interface
- **xtask:** Fetch and verify the pinned PawnIO modules
- **hw:** Add the read-only bus layer over PawnIO
- **pawnio:** Name STATUS_PRIVILEGED_INSTRUCTION
- **hw:** Add the Intel CPU temperature and power provider
- **hw:** Support chip detection in the Super I/O bus layer
- **hw:** Add the Super I/O hardware monitor providers
- **hw:** Add the DIMM temperature provider
- **hw:** Restrict SMN reads to the thermal block
- **hw:** Add the AMD Zen temperature and power provider
- **hw:** Let a provider mark single sensors as needing the driver
- **proto:** Define the sensor worker protocol
- **svc:** Read sensors through a worker process
- **ui:** Fold per-thread and per-core readings away
- **hw:** Keep the SPD page select behind the spd-paging feature
- **hw:** Let a provider say why its last sample had no values
- **hw:** Decide in one place what the driver gives this machine
- **hw:** Add the driver_sensors example
- **sensors:** Read what the PawnIO driver gives this machine
- **ui:** Give the app an icon
- **ui:** Choose the colours on the command line
- **hw:** Add the fan-curve engine
- **hw:** Add the fan-control board catalog and loader
- **hw:** Add the fan-control feature and a narrow Super I/O fan write
- **hw:** Add the fail-safe fan controller behind fan-control
- **hw:** Add the NCT677x fan channel behind fan-control
- **catalog:** Add five performance tweaks with Microsoft sources
- **hw:** Read the chipset temperature through IntelPCHThermal
- **hw:** Probe the chipset temperature as its own feature
- **proto:** Describe fan control in the status and the worker protocol
- **hw:** Say what the fans of this machine allow and why
- **hw:** Keep the saved BIOS registers in a file that survives a crash
- **hw:** Run a profile's fan curves on a validated board
- **hw:** Hand the Super I/O chip the probe found to its caller
- **sensors:** Follow the profile's fan curves in the worker
- **svc:** Show the fans in the status command
- **svc:** Hand the profile's fan curves to the sensor worker
- **ui:** Add a Fans page at the Advanced level
- **ui:** Add demo scenarios for fan control
- **ui:** Let the user hide a sensor

### Fixes

- **catalog:** Cite the page that states the value for consumer features
- **hw:** Keep the total CPU load when one processor steps back a tick
- **hw:** Read the GPU perf data again when it comes back empty
- **hw:** Label the SMBIOS processor max speed as the socket's limit
- **hw:** Use the fixed ioctl_smbus_xfer signature
- **ui:** List the sensors before asking for the status
- **svc:** Print byte readings with a binary prefix
- **svc:** Replace a sensor worker that failed
- **svc:** Keep enforcing while the sensor worker probes
- **ui:** Name the details expander of each tweak
- **ui:** Make the custom action hints one valid example
- **ui:** Treat raw board inputs as detail and do not colour them
- **hw:** Read a SATA drive's temperature from SMART attribute 194
- **hw:** Do not offer an Intel package power meter that reads far below the TDP
- **ui:** Shorten the note about readings left to the Advanced level
- **ui:** Defer to the system colours under a contrast theme
- **ui:** Drop the limits line of a fan without a curve
- **scripts:** Give a test instance its shortcut and Installed apps entry

### Documentation

- **research:** Record the PawnIO interface and the UI toolkit choice
- Add the tweak catalog authoring guide
- Describe the product, its architecture and its security model
- **architecture:** Rejoin the measurements table
- **research:** Correct the SPD5118 format and mark what is replay-only
- **research:** Record what the providers found on the reference machine
- **readme:** Describe the app, the installer and the three programs
- Describe the sensor worker's protocol and trust, and what a build downloads
- **ui:** Add the glossary and the review procedure
- **research:** Record the fan-control registers and the validation gate
- **readme:** Say where fan control stands
- **research:** Document what is known about IFEO PerfOptions
- **research:** Drop an unsupported claim about the Regmon trace
- **research:** Record the IntelPCHThermal module and what this PC reads
- **glossary:** Add the fan terms
- **fans:** Document the fan curves of a profile
- Record how fan control is wired and why it runs in the worker
- **readme:** Mention the chipset temperature

### Refactoring

- **hw:** Share the little-endian buffer readers
- **hw:** Share the sample backoff between bus providers

### Tests

- **catalog:** Validate the built-in catalog against the editorial rules
- **svc:** Accept a test run without an interactive session
- **hw:** Check the registry QWORD read and the adapter memory query on real data
- **hw:** Replay the recorded NCT6779D and Xeon registers
- **hw:** Sample every provider of the driver probe for ten seconds
- **ui:** Give the demo board raw inputs

### Build and CI

- Check formatting, lints, tests, the release build and its size
- Keep the sensor worker with the service artifact
- Package, install and uninstall with PowerShell scripts
- Build a draft release from a version tag
- Sign the package's own files when given a certificate
- Move upload-artifact to v7
- **xtask:** Fetch the IntelPCHThermal module with the others
- Lint and test the fan-control feature tier

### Chores

- Bootstrap the cargo workspace
- **scripts:** Drive the app through UI Automation
- **scripts:** Measure the idle service against its budget

