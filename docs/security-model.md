# Security model

SysPilot runs a LocalSystem service that changes system settings on request and
can run commands. That is exactly the shape of a local privilege escalation if
any part of the boundary is soft. This page states the boundary and what holds
it.

## Who may do what

| Caller                                   | May                                                        |
| ---------------------------------------- | ---------------------------------------------------------- |
| Any local signed-in user                 | Read status, catalog, entry states, sensors, system info. Ask for the tuning devices to be looked at again (`RefreshTuning`) and the memory management settings to be read again (`RefreshMmAgent`, at most once in 10 s), which change nothing. |
| An elevated administrator                | Everything: change settings, read and replace the profile, look for and install an update. |
| Remote callers                           | Nothing. The pipe rejects remote clients.                  |

**The rule: no request from a non-elevated caller may cause the service to
write to the system or reveal the profile.** The app's Simple and Advanced
levels are a presentation choice and are not part of this boundary.

"Elevated administrator" is tested with `CheckTokenMembership` against the
Administrators group on the caller's impersonated token. For an administrator
who has not elevated, that group is deny-only and the test is false. The check
happens in the service, once per connection, after the first message (a client
that asks for dynamic context tracking can't be impersonated before the service
has read from the pipe, and any local user can ask for it).

## What protects the boundary

### The pipe

- The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`. If the
  name is taken, the service refuses to start rather than share it, so another
  process cannot pre-create the pipe and sit between app and service.
- `PIPE_REJECT_REMOTE_CLIENTS`.
- The ACL gives authenticated users read and write data only, without
  `FILE_CREATE_PIPE_INSTANCE`: they can connect but cannot add instances.
- The service serves 32 connections at once. One that has not sent a complete
  `Hello` within 5 seconds is closed (decision 30). One that completes the
  handshake keeps its slot for as long as it likes. One account holds at most
  16 of the 32, silent connections included, so a single user can't keep the
  others out: the service names the account from the client's process token the
  moment the pipe connects, before anything is read, and refuses a 17th
  connection at once, freeing its slot (decision 52). A connection that waits
  for the event loop to answer looks every 20 seconds for its client and gives
  its seat back when the client has left, so a busy loop can't be made to keep
  them (decision 57). All the clients whose
  process can't be read share a smaller allowance of 4, because a user can make
  their own process unreadable (a token whose DACL grants the service nothing)
  and would otherwise hold two allowances: that leaves 12 of the 32 slots free
  for everyone else. Slots kept back for administrators are not implemented.
- Clients connect with `SECURITY_IDENTIFICATION`, so the service can identify
  them but cannot act as them. The service reverts to itself immediately after
  the check and distrusts the result if reverting fails.
- Clients verify that the pipe is owned by LocalSystem or Administrators before
  sending anything. An elevated app will not take instructions from a pipe a
  standard user created.

### The sensor section

- Standard users have read access to `Global\<instance>.Sensors`, so one of
  them can open it and keep the handle, which keeps the kernel object alive
  after the service stops. The service doesn't refuse to start for that
  (decision 80): it adopts an existing section whose owner is LocalSystem or
  Administrators and empties its sample, so a user who holds a handle can't
  keep the service down.
- Any other owner is refused and the service doesn't start, as with the pipe
  and the data directory. A standard user can't create objects in `Global\`
  (that takes `SeCreateGlobalPrivilege`), but LocalService and NetworkService
  can, so an object owned by one of them is not taken.
- Only one process writes: the service holds the first instance of its pipe
  before it creates the section, so two services of one instance never adopt
  the same section.
- The service doesn't change the access list of a section it adopts. Owners
  can change it, so an owner of SYSTEM or Administrators is already trusted
  with the section.

### The data directory

The profile can contain commands that the service runs as LocalSystem. Whoever
can write the profile is LocalSystem.

- `%ProgramData%` lets every user create subdirectories. The service therefore
  never trusts a data directory because it exists. It creates the directory
  with an explicit owner (Administrators) and a protected ACL (LocalSystem and
  Administrators only), and if the directory already exists with any other
  owner it refuses to start.
- The owner is set explicitly because a directory created by an elevated
  administrator is otherwise owned by that user's own SID, the same SID the
  user has without elevation, and the check could not tell the two apart.
- The `logs` subdirectory additionally grants users read access. Sensor logs
  are not secrets, and nothing is ever read back from that directory.

### The executable

- `install` registers the product service only from under `Program Files`,
  where standard users cannot replace the file.
- The service command line is quoted.
- The catalog is compiled in. There is no catalog file to tamper with.

### The sensor worker

- The service starts `syspilot-sensors.exe` by its full path next to its own
  executable. Nothing is searched for, so the worker is as hard to replace as
  the service.
- The worker takes no arguments and no instructions beyond "one more sample".
  With `fan-control`, which no release has, it also takes the fan curves to
  follow and is told when the PC sleeps and wakes.
  It is given nothing but its standard streams, so a client cannot reach it,
  and what it sends back is decoded with the same bounded decoder as the pipe.
- A worker that stops answering is dropped after 750 ms and terminated. It
  cannot stall enforcement.
- The worker runs in a job object that ends it when the service's process
  ends, so a worker stuck in a bus read does not outlive a crashed service and
  share the bus with the next one (decision 82).

### Updates

A service that installs new versions of itself is a way to run code as
LocalSystem on every machine that has it. What a release must get past:

- **The service does not download or verify anything.** It starts
  `syspilot-update.exe` by its full path next to its own executable, for one
  job, and reads one line of a fixed vocabulary from it. A version text that
  is not digits and dots is discarded. The updater is given no instructions
  beyond "look" or "install into this directory".
- **Only an elevated administrator can ask** for a look, an installation or a
  change of the update mode. The daily look needs nobody.
- **The update companion runs elevated, so it runs from where only
  administrators write.** The app copies `syspilot-companion.exe` into
  `companion\` in the data directory and starts it with its own token, which
  the companion passes on to the app it opens afterwards. The app creates that
  folder only inside a data directory that already exists and is owned by
  SYSTEM or Administrators, as the service leaves it. That directory is
  `X:\ProgramData\<instance>` on the drive that `GetSystemWindowsDirectoryW`
  names, which comes from the kernel: not from `%ProgramData%`, and not from
  the known folder API either, which expands `%SystemDrive%` from the
  environment. An elevated process takes its environment from the user's
  profile, and the user can set both variables, so a path from either can
  lead to a share or a drive they control. The drive must be a plain letter
  (a UNC or `\\?\` path is refused), and the data directory and the folder
  are each checked, on their open handles, to be on the same volume as the
  Windows directory. It
  opens the data directory and the `companion` folder themselves, not what a
  link there points at, and refuses a link, a file, or an owner other than
  SYSTEM or Administrators, for the folder whether it was there or just made;
  so a junction the user planted, there or anywhere they point it, is refused
  even when it leads to a folder SYSTEM owns. It makes the folder with
  Administrators as its owner, since an elevated administrator's own folders
  are otherwise owned by their account, which their unelevated session can
  then change the access list of. Older versions made it that way, so a real
  `companion` directory with another owner, inside the data directory just
  checked and held, is removed and made again with the right owner; nothing is
  followed while removing, a link inside it goes as the link and not what it
  points at, and a link named `companion` is refused, never removed. If
  something in it can't be removed, such as a companion still running from it,
  the launch is refused with that reason. It never creates the data directory
  itself, which would take the open permissions of `%ProgramData%`. An owner
  says who made a folder, not who can write in it, and a folder made with
  `O:BA` inherits its parent's access list. So, every time and before the
  copy, the app sets the `companion` folder's access list through its handle:
  protected, SYSTEM and Administrators with full control and nobody else,
  inherited by what is made inside afterwards
  (`D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`, the service's entries). It is set
  on the folder alone and not passed down to what is already there, which is
  removed instead. If it can't be set, the launch is refused. Anything in
  the folder at that point, which anyone who could write it may have put
  there, is removed without following links, so the copy is the only thing in
  it when the companion starts. Both folders stay open, shared for reading
  and writing but not for renaming or deleting, until the copy has started,
  so nothing along the path can be swapped between the check, the copy and
  the start; the copy and the start still name the file by path. That is
  safe because only SYSTEM and Administrators can open either folder for
  writing (the data directory's access list and the one set on `companion`),
  so nobody else can turn one into a mount point while it is held, unlike the
  user's folders in "The app's preferences" below, where the file is opened
  relative to the held handle. What the
  app reads of the data directory is its owner, volume and type, not its
  access list: it trusts the service's setup of that. The companion is
  linked with `/DEPENDENTLOADFLAG:0x800`, so its static imports, which
  include libraries that are not on Windows' fixed list of system libraries
  (`dwmapi.dll`, `d2d1.dll`, `dwrite.dll`), load from `System32` only and
  never from its own folder. The companion
  sends no request: it reads the handshake and the status, with the same
  check of the pipe's owner as the app. Its window loads only Windows' own
  libraries (Direct2D, DirectWrite, DWM, UI Automation), never the
  `DWriteCore.dll` that ships beside the app, and the folder it runs from,
  which Windows searches first for them, is that administrators-only one.
- **The download lands where only LocalSystem and Administrators can write**:
  `updates\` in the data directory, with the same protected ACL as the
  profile. Between verification and installation nobody else can replace the
  file. The download is one open file from its creation to its rename to the
  package's name, shared for reading only, and the hash is read through that
  handle: a second updater in the same directory (decision 50 lets the first
  outlive a service restart) can't write, delete or rename it, and the package's
  name only ever comes from that rename (decision 74).
- **A signature from a pinned key, over the whole package.** The keys are in
  `installer/update-signers` and compiled into the updater. The signature is
  an OpenSSH file signature; the updater accepts only Ed25519, SHA-512 and the
  namespace `syspilot-update`, so a signature the same key made for anything
  else (a commit, a login) is not a release. Nothing in the package is read
  or run before this check passes, and a package that fails it is deleted.
- **The network is not trusted.** WinHTTP validates GitHub's certificate, but
  the tag, the redirect and every byte are treated as hints. Downloads are
  capped in size. A release without a signature is not offered at all.
- **No going back.** After the signature, the package must declare the
  version its tag named, which must be newer than the running one; Windows
  Installer refuses a downgrade as well. A signed old release cannot be
  replayed as a new one.
- **The signing key is not on GitHub.** CI builds a draft release without it;
  the maintainer signs with a key held in an SSH agent that asks before each
  use. Taking over the repository or a workflow does not yield a release that
  installed copies accept: nothing is offered until the maintainer signs the
  draft. `cargo xtask sign-release` signs only a package whose `ProductVersion` is the
  tag's and whose `ProductName` and `Manufacturer` are the product's, so a
  draft that holds a package of another version is not signed.
- **Windows Installer does the installing**, started by its full path in the
  system directory, with no window. A failed installation is rolled back.

What this does not defend against: the release key itself being stolen, and
a maintainer signing a bad build. The first is why a second, offline key
should be listed before it is needed; the second is what review is for. A
draft whose package was swapped for a rebuilt one of the same version is the
second case: the properties the script checks are the same, so only the
maintainer's own check of the build tells them apart.

### Tuning

Tuning lets the service change how a device runs, so what can reach it
matters:

- **Only an elevated administrator can change a setting or ask for it to be
  applied again.** Anyone may read the status, which shows the values.
- **Values go through the vendor's driver, never to the hardware.** The
  tuner calls the interface the vendor publishes for its own tuning tool. The
  driver states the range of each value; the tuner checks every value of a
  setting against it before the first write. The service also checks a
  setting against the ranges of its last look before it stores the setting;
  before the first look, only the tuner's check applies.
- **The service loads no vendor library.** It starts `syspilot-tune.exe` by
  its full path next to its own executable, with no arguments, hands it one
  job on its standard input and reads one report, decoded with the same
  bounded decoder as the pipe. The vendor's library is loaded by name from
  the system directory only.
- **A tuner that hangs is terminated** after 15 seconds. It cannot stall
  enforcement.
- **Values that stop Windows are not set again unasked.** A mark is written
  to `state\` before values are set and removed once the machine has run
  with them for a minute, or the service stops normally. A service that
  finds the mark at start sets nothing until an administrator changes the
  setting or asks for it again.

What this does not defend against: a value inside the driver's range that
this device cannot hold, set by an administrator who was asked first. The
values do not survive a restart of the machine by themselves, and the mark is
what keeps SysPilot from putting them back.

### Removal

Removing SysPilot runs `syspilot-svc uninstall` as LocalSystem. Unless
settings are kept, it puts every tuned device back to its driver's defaults.
It deletes the data directory and, for each user profile, the app's
preferences file. In a user's profile it opens that one file without following
a link, checks through the open handle that the file is a plain file at exactly
that path, and deletes it through the same handle. A junction planted in the
path, before or during the removal, cannot point the file's deletion at anything
else. The directory around it is then removed by path, which succeeds only on an
empty directory, so it can never delete anything that holds data.

Once the service is deleted, removing the data directory is best effort. A
standard user can hold a handle in `logs`, which they may read, and that stops
the directory from being deleted. The removal then reports what is left and
finishes, because failing at that point would leave the service gone with no
way to retry.

### The app's preferences

The app keeps its preferences in the user's own folder, and when an
administrator's credentials elevated the app for a standard user, it keeps
those of the user signed in to the session, not the administrator's
(decision 70). The standard user owns the folders on the way, so a process
with an administrator's rights must not trust the path:

- Each folder from the profile folder to the instance's is opened without
  following a link, checked on the open handle (a real directory, on the
  volume of the Windows directory, owned by the signed-in user, SYSTEM or
  Administrators) and held open until the read or write ends. Nobody can
  rename or delete a held folder, or one that contains it.
- Every folder below the profile folder is opened, or made, by name inside
  the held folder above it, never by path. A held folder can still be emptied
  and turned into a mount point; a path through it would lead to a folder
  elsewhere whose owner passes the check, and a name looked up in the handle
  fails instead.
- The profile folder comes from the profile list in `HKLM`, which only
  administrators write, read unexpanded. It never comes from `%USERPROFILE%` or
  `%LOCALAPPDATA%`.
- The file is never named by path. It is opened, made, removed and renamed by
  name inside the instance folder's handle, so a mount point the user sets on
  that folder after the check (they may, while it is empty) can't redirect it:
  the system refuses to resolve a name in it, so the read or write fails.
- The file is read without following a link. It is written to a new sibling
  that is renamed over it, after removing what stood at the sibling's name, so
  a link or hard link planted there is never written through.
- A failed check sends the read and write to the running account's own file,
  silently, and both choose by the same walk. A write that fails after the
  checks pass is an error the app shows, not a fallback. The preferences hold
  no secret and change nothing in the system.

### Commands

- A command's program must be an absolute path or start with a `%Variable%\`
  root; nothing is resolved through `PATH`. The root is expanded from the
  environment the command runs in: the signed-in user's for a command that
  runs as the user, the service's for one that runs as LocalSystem. Arguments
  are never expanded.
- Commands are started without a shell, with arguments passed as an array and
  quoted by the launcher, inside a job object that kills the process tree when
  the command returns, on timeout or not.
- Catalog entries do not use commands. They exist for custom actions, which
  only an elevated administrator can define.

### Input

- Frames are limited to 1 MiB and decoded with a bounds-checked decoder.
- Every action, profile and custom entry is validated before it is stored or
  applied, and a rejected profile is rejected whole.
- A stored profile that fails validation at start is set aside and reported;
  the service starts with nothing enabled and reverts what was applied. A
  stored file that isn't UTF-8 (a profile saved as UTF-16 by Windows PowerShell
  5.1) is handled the same way, and the copy keeps its bytes. A file that can't
  be read after a few tries (another program holds it open, access is denied)
  is neither set aside nor replaced: the service reverts and applies nothing
  new, refuses changes to the profile, and reads it again later (decision 54).
  Only a missing file counts as nothing stored.

### The driver

- SysPilot talks to PawnIO only through its documented device interface.
- The modules it loads are the PawnIO project's own. The build fetches them
  pinned by SHA-256, a release puts them in `pawnio-modules` next to the
  executables (under `Program Files`, where standard users cannot write), and
  the driver itself refuses any module not signed with the PawnIO key.
- Only the sensor worker opens the driver. The service does not, and the app
  cannot.
- The default build writes no raw hardware registers: no fan duty, no MSR, no
  SMBus device registers. Fan duty writes exist only with the `fan-control`
  feature, and the one SMBus write (the SPD page select) only with `hw`'s
  `spd-paging` feature. No release has either. Tuning goes through the
  vendor's driver, not to registers (decision 21).

## What SysPilot does not defend against

- An administrator. Anyone who can elevate can already do everything SysPilot
  can.
- Malware already running elevated or as LocalSystem.
- Another program that keeps rewriting a setting. SysPilot reports the conflict
  (*contested*) instead of escalating it.
- Settings Windows protects. They are reported as not enforceable.

## Reporting a vulnerability

See [SECURITY.md](../SECURITY.md).

## Process rules

The Processes page enumerates processes as the caller. Only elevated
administrators can read rules and history or change scheduling. A rule
selects by full image path, so a replacement executable at that path
inherits the rule. Review who can write to that directory before raising
priority. The service treats process events as hints and checks the open
handle before writing ([decision 96](decisions.md#96-run-process-rules-on-launch-and-identify-instances-by-creation-time)).
