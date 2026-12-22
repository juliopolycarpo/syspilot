# Tweak catalog

The built-in tweaks live in `catalog/tweaks/` as TOML. They are plain data: the
service loads them, the UI lists them, and the engine applies and keeps them.
The service's copy has no texts but the titles; the app and the command line
have the rest ([decision 100](decisions.md#100-the-service-carries-the-catalog-without-its-descriptions)).
This page is the authoring guide. The schema itself is in
`crates/proto/src/catalog.rs` and `crates/proto/src/action.rs`.

## Layout

One file per category, named after it:

| File               | Category    | Holds                                              |
| ------------------ | ----------- | -------------------------------------------------- |
| `performance.toml` | performance | Responsiveness, latency and throughput.            |
| `power.toml`       | power       | Power plans, processor power management and sleep. |
| `privacy.toml`     | privacy     | Data sent to Microsoft or exposed to apps.         |
| `security.toml`    | security    | Attack surface, exploit mitigations and audits.    |
| `updates.toml`     | updates     | Windows Update: when, what and the restarts.       |
| `reliability.toml` | reliability | Stability and recoverability.                      |
| `other.toml`       | other       | Interface and quality-of-life adjustments.         |
| `edge.toml`        | edge        | Microsoft Edge's own settings, through its policies. |
| `region.toml`      | region      | The Windows Time service's corrections and spelling. |

Every entry is a `[[tweak]]` table with one or more `[[tweak.action]]` tables
after it. Entry IDs are dot-separated lowercase words (`[a-z0-9-]`, at most 80
characters), start with the category (`privacy.advertising-id`) and are unique
across all files. Profiles list the IDs they enforce, so do not rename an ID
without migrating them: add the old and new IDs to `RENAMED` in
`crates/svc/src/catalog.rs`, which carries profiles and applied settings over
when the service starts.

The power entries are shown on the app's Power page, under the plans and
settings Windows offers there. Those plans and settings are not catalog
entries: they are the user's own values, set directly and kept only when the
user asks (the profile's `power` section).

The region entries are shown on the Time and language page, under the time
zone, the clock and the user's languages, which are likewise the user's own
values (the profile's `region` section) and not catalog entries.

The Edge entries have a page of their own and are about one app, not one
concern: Edge's privacy settings are Edge entries and not privacy entries.
Each sets one of Edge's mandatory policies, a machine value under
`SOFTWARE\Policies\Microsoft\Edge`, and cites that policy's page in Edge's
policy reference (`https://learn.microsoft.com/deployedge/...`). No other entry
writes Edge's policies. Edge says that it is managed by an organization while
any of its policies is set, which the page tells the user. A policy that Edge
honors only on a domain-joined or MDM-enrolled PC, such as the default search
provider, does nothing on a home PC and is not an entry. Nor is one that
applies only to work or school (Entra ID) profiles, such as the Copilot button
in the toolbar. Don't go by a policy page's field "Applies to a profile that is
signed in with a Microsoft account": on Edge 158, on a PC that isn't managed,
policies whose page says no still applied to such a profile. Write "takes
effect when Edge is opened again" in `side-effects` for a policy whose page
says it needs a browser restart, and leave `reboot` out: that field is about
Windows.

## Fields

| Field          | Required         | Meaning                                                                                      |
| -------------- | ---------------- | -------------------------------------------------------------------------------------------- |
| `id`           | yes              | Stable identifier, see above.                                                                |
| `title`        | yes              | Sentence case, at most 60 characters, no trailing period.                                    |
| `summary`      | yes              | What the user will notice, in plain words, ending with a period. Shown at both levels.       |
| `detail`       | Advanced entries | The mechanism: policy name, key, value, what each value means, which editions honor it.      |
| `level`        | yes              | `simple` or `advanced`.                                                                      |
| `category`     | yes              | `performance`, `power`, `privacy`, `security`, `reliability`, `other`, `edge`, `region` or `updates`. Must match the file. |
| `section`      | Edge entries     | Heading the entry is listed under on its page, in sentence case. Required for Edge entries; the `region` entries use it too, and other categories can. The entries of a section follow each other in the file. |
| `direction`    | security entries | `hardens` or `weakens`. Allowed on other categories when it is meaningful.                   |
| `risk`         | weakening        | The danger in plain words, ending with a period.                                             |
| `side-effects` | optional         | What else changes or stops working. Leave it out when there is nothing to say.               |
| `reboot`       | optional         | `none` (default), `sign-out` or `restart`: what must happen before the change is complete.   |
| `source`       | yes              | One primary Microsoft page, see [Sources](#sources).                                         |
| `min-build`    | optional         | First Windows build the entry applies to: `22000`, `22621`, `26100` or `26200`.              |
| `audit`        | optional         | `true` for detect-only entries, see [Audit entries](#audit-entries).                         |
| `triggers`     | optional         | When the engine re-evaluates the entry: `boot`, `logon`, `resume`, `change` or `{ interval = secs }` (60 or more). Leave it out for the defaults of the actions. |
| `requires`     | optional         | IDs of the entries this one does nothing without, see [Requirements](#requirements).         |

A `[[tweak.choice]]` table after the actions offers one of several values, see
[Choices](#choices).

## Actions

Use TOML literal strings (single quotes) for registry paths so backslashes need
no escaping.

```toml
# Registry value. scope is "machine" (HKLM) or "user" (HKCU of every logged-on
# user). key has no hive prefix and no leading backslash. data is one of
# { dword }, { qword }, { sz }, { expand-sz }, { multi-sz }, { binary } or "absent".
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Windows\DataCollection', name = "AllowTelemetry", data = { dword = 1 } }

# Service start type: automatic, automatic-delayed, manual or disabled.
[[tweak.action]]
service = { service = "DiagTrack", start = "disabled" }

# Power setting, kept in every power plan. Give ac, dc or both.
[[tweak.action]]
power = { subgroup = "0012ee47-9041-4b5d-9b77-535fba8b1442", setting = "6738e2c4-e8a5-4a42-b16a-e040e769756e", ac = 0 }
```

The schema also has a `command` action. The built-in catalog does not use it:
every built-in entry must be reversible by the engine without running code.
A command runs in a job object that ends every process it started when the
command returns, whether it finished or timed out. A command must not start
something meant to keep running (`cmd /c start ...`, a script that launches a
helper): that process ends with the command.

## Rules

### Sources

- Every entry cites one primary Microsoft page: `learn.microsoft.com`,
  `support.microsoft.com`, `devblogs.microsoft.com`, `techcommunity.microsoft.com`,
  `www.microsoft.com`, `msrc.microsoft.com` or `docs.microsoft.com`.
- The page must state the exact key, value, service or GUID, and what the data
  means. Open it and check; do not copy from a blog, forum or Q&A answer.
  A setting that fails this goes in [custom action recipes](custom-recipes.md)
  instead, with what is not known about it.
- Use locale-free URLs (`https://learn.microsoft.com/windows/...`, never
  `/en-us/`). Add an anchor only when you have confirmed it exists on the page.
- Prefer `HKLM\SOFTWARE\Policies\...` keys: they are the documented way to set a
  behavior by policy.
- If the page names the value but not the data, or a GUID is documented on a
  sibling page, say so in the pull request. Drop the entry when no Microsoft page
  states the value.

### Levels

- **Simple** entries are safe, reversible, do not weaken anything and use no
  jargon. The summary says what the user will notice. The schema rejects a Simple
  entry that weakens anything or cannot be reverted exactly.
- **Advanced** entries cover everything else and need a `detail`.
- Security entries are always Advanced and always have a `direction`.
- An entry that `weakens` is Advanced and has a `risk` that a non-expert can
  read.

### Audit entries

Set `audit = true` for facts Windows does not let software change or that are
unsafe to change from here: Secure Boot, the UAC configuration, firmware state.
An audit entry is category `security`, direction `hardens`, and its action holds
the value that counts as compliant. It is reported and never applied. Keep them
to a handful: the test accepts 5 to 10.

### Protected settings

Defender tamper protection and similar protected settings are included only when
Microsoft documents the key. Say in `side-effects` that Windows may refuse the
change.

### Requirements

Give `requires` to an entry that has no effect while another entry is off:
a setting of a feature that the other entry turns on. Don't use it for
entries that merely go well together.

```toml
requires = ["reliability.storage-sense"]
```

- A required entry is one the user can turn on: not a check (`audit`) and
  not one that weakens or has a choice with a `risk`.
- A Simple entry requires Simple entries only, because the Simple level
  doesn't show the others.
- An entry's `min-build` is at or above that of what it requires.
- An entry that weakens has no `requires`: turning it on already asks one
  question.
- Requirements may form a chain, never a cycle, and may name entries of
  another file.

### Choices

An entry is a switch when only one value is worth keeping. Give it choices
when Microsoft documents more than one that people want kept: the feature
kept on or kept off, or one of several levels or intervals.

```toml
[[tweak.action]]
registry = { scope = "machine", key = 'SOFTWARE\Policies\Microsoft\Edge', name = "HubsSidebarEnabled", data = { dword = 0 } }

[[tweak.choice]]
key = "on"
label = "Always shown"
effect = "The sidebar is always there."
values = [1]

[[tweak.choice]]
key = "off"
label = "Never shown"
effect = "The sidebar is never there. The Copilot button in the toolbar stays."
values = [0]
```

- `values` holds one number per action, in the order of the actions. Each
  action is a `dword` or a power setting, and its own data is that of the
  default choice.
- The default is what `enable` and a profile that only lists the ID keep. Don't
  change it once released: that would change what those profiles mean.
- An entry that `requires` this one needs its default choice. Make the default
  the one that turns the feature on when another entry builds on it.
- The title names the setting ("Sidebar in Edge"), because "Turn off the
  sidebar: On" says two things. The summary says what is decided, and each
  `effect` what the user will notice.
- A choice whose value weakens the PC has a `risk`, which the app shows before
  it is kept. Only an Advanced entry can have one.
- The page must state every value, not only the default. Leave out a value that
  only hands the choice back to the user: "Leave alone", which the app adds to
  the list, does that.
- Say that Windows locks the setting only when its page does.
- `key` goes into profiles. Rename one only with a migration.

### Out of scope

The catalog does not turn off Windows Update as a whole, Defender real-time
protection, the firewall, UAC or SmartScreen. UAC may appear as an audit entry.

It does not uninstall apps or Windows features either. Turning an entry off
must put back what was there, and the engine can't reinstall an app. A policy
that makes Windows remove a feature, such as `AllowRecallEnablement` for
Recall, is fine: the entry writes a registry value, and `side-effects` says
what turning it off doesn't bring back.

### Wording

- Titles and summaries use "Turn on" and "Turn off", "Require", "Block" and
  "Limit". Do not start a title with "Disable", "Enable", "Activate",
  "Deactivate" or "Do not": next to a switch that is on, "Do not restart
  automatically" reads as a double negative. Titles are unique.
- One term per concept across the catalog, US English (the test rejects
  "colour", "grey", "licence", "organisation", "behaviour" and "customis…"), no
  marketing words ("boost", "turbo"), no exclamation marks. Titles, summaries,
  risks and side effects use contractions ("can't", not "cannot"; "doesn't",
  not "does not"), as the app does, and the test rejects the other forms; the
  technical `detail` may use either.
- One concept per entry. Several values are fine when they are one switch
  (the three activity history policies); two switches are two entries.
- Capitalize only the first word of a title and proper nouns. Add a product name
  to `PROPER_NOUNS` in `crates/proto/tests/builtin_catalog.rs` when you need one.

### Ownership

A registry value, service or power setting belongs to exactly one entry. Two
entries writing the same target would fight over it, so the test rejects the
second one. Opposite choices of one setting are not two entries.

## Example

```toml
[[tweak]]
id = "security.smb1-server"
title = "Turn off the SMBv1 server"
summary = "This PC no longer accepts SMBv1 connections. SMB 2 and SMB 3 keep working."
detail = '''Sets HKLM\SYSTEM\CurrentControlSet\Services\LanManServer\Parameters\SMB1 (REG_DWORD) to 0. The value does not exist by default and the default is enabled. Microsoft states that SMBv1 has significant security vulnerabilities and strongly encourages you not to use it.'''
level = "advanced"
category = "security"
direction = "hardens"
side-effects = "Old computers and software that only speak SMBv1 can no longer connect to shares on this PC."
reboot = "restart"
source = "https://learn.microsoft.com/windows-server/storage/file-server/troubleshoot/detect-enable-and-disable-smbv1-v2-v3"

[[tweak.action]]
registry = { scope = "machine", key = 'SYSTEM\CurrentControlSet\Services\LanmanServer\Parameters', name = "SMB1", data = { dword = 0 } }
```

A Simple entry is shorter: `detail` is optional and `side-effects`, `reboot` and
`direction` are only there when they apply. `privacy.advertising-id` in
`privacy.toml` is one.

A weakening entry adds `direction = "weakens"` and a `risk`:

```toml
direction = "weakens"
risk = "Programs running on this PC can read memory they shouldn't be able to see."
```

## Translations

The app shows an entry in the user's language from
`catalog/translations/<tag>/<category>.toml`, one file per catalog file and
language. Each `[[tweak]]` there has the entry's `id` and its translated
`title` and `summary`, plus `risk` and `side-effects` when the English entry
has them. `detail` stays in English: it is the Advanced level's technical
text, with policy paths and registry values. An entry with choices has a
`[[tweak.choice]]` for each, with its `key`, `label`, `effect` and, when the
English one has it, `risk`. A `[section]` table at the top
of the file translates the file's `section` headings, keyed by the English
heading. A new or reworded entry or heading needs the same change in every
language's file.

```toml
[[tweak]]
id = "security.smb1-server"
title = "Desativar o servidor SMBv1"
summary = "Este PC deixa de aceitar conexões SMBv1. SMB 2 e SMB 3 continuam funcionando."
side-effects = "Computadores e programas antigos que só usam SMBv1 não conseguem mais se conectar aos compartilhamentos deste PC."
```

## Validate

```sh
cargo nextest run -p syspilot-proto --test builtin_catalog
cargo nextest run -p syspilot-text --test catalog_translations
```

The test parses every `*.toml` file under `catalog/tweaks/` with
`Catalog::parse_all` and then checks the rules above: one file per category,
IDs, titles (including that each is unique), summaries, wording (spelling
included), sources, levels, directions, risks, audit
entries, `min-build`, no `command` actions, one owner per target, Edge entries
setting Edge policies only, and sections in one run each. Each rule is
a separate test and lists every offending entry:

```
(catalog entry "privacy.x"): expected title <= 60 chars | received: 71
```

The test checks shape, not truth. Reviewers still open the cited page and confirm
that it says what the entry claims.

`catalog_translations` checks that every language translates every entry,
names no ID the catalog lacks, and has a `risk` and `side-effects` exactly
where the English entry does, and a heading for every section, each
different from the English text. A key it
doesn't know, such as a misspelt `side_effects`, fails the parse.
