<#
.SYNOPSIS
    Writes a minidump of a running process: its threads and their stacks, its
    loaded and unloaded modules and the state of each thread, without the rest
    of its memory.

.DESCRIPTION
    Calls MiniDumpWriteDump from dbghelp.dll, which is what the dumpers of
    Windows call, and says the error Windows gave when it fails. It replaces
    `rundll32 comsvcs.dll, MiniDump <pid> <file>`, which exits with 0x80070057
    and no file when nothing follows the file on the command line. Windows
    PowerShell 5.1's Start-Process ends the command line with a space and
    PowerShell 7's doesn't, so it worked in the first and failed in the
    package test on CI, which runs in the second (#251).

    Write-DiagnosticDump (app-diagnostics.ps1) starts this script in a process
    of its own. MiniDumpWriteDump suspends the target and reads it, so a target
    that hung can hold the dumper too; a call can't be stopped from outside,
    a process can.

    The target is opened with PROCESS_QUERY_INFORMATION and PROCESS_VM_READ,
    the access MiniDumpWriteDump documents for a dump without handle data. The
    flags are MiniDumpWithUnloadedModules, MiniDumpWithProcessThreadData and
    MiniDumpWithThreadInfo on top of the default, which already holds every
    thread's stack: about 0.6 MB for a shell. MiniDumpWithFullMemory is not
    used, it comes out in hundreds of MB.

    Exit code 0 when the dump is at -Path. Otherwise 1, no file is left at
    -Path, and the one line that says which call failed, with its error, is in
    "<Path>.error".

.PARAMETER ProcessId
    The process to dump.

.PARAMETER Path
    The file to write. It is replaced if it exists. A relative path is
    relative to PowerShell's current location.

.EXAMPLE
    ./scripts/dump-process.ps1 -ProcessId 1234 -Path ./target/package-test/app.dmp
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [int] $ProcessId,
    [Parameter(Mandatory)] [string] $Path
)

$ErrorActionPreference = 'Stop'

# A full path for .NET, which resolves a relative one against the process's
# directory, not PowerShell's location, while the cmdlets below use the
# location: the dump and its reason file would end up in two folders. An
# absolute -Path stays as it is, and the file need not exist yet.
$Path = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)

# Guarded so that a second run in the same session does not re-add the type.
if (-not ('SysPilot.MiniDumper' -as [type])) {
    # Written for the C# 5 compiler of Windows PowerShell 5.1 as well as the
    # one of PowerShell 7. Add-Type already has `using System` and
    # `using System.Runtime.InteropServices` in front of this: the 5.1
    # compiler fails the build on a second one.
    Add-Type -Namespace SysPilot -Name MiniDumper -MemberDefinition @'
[DllImport("kernel32.dll", SetLastError = true)]
static extern IntPtr OpenProcess(uint access, bool inheritHandle, uint processId);
[DllImport("kernel32.dll", SetLastError = true)]
static extern bool CloseHandle(IntPtr handle);
[DllImport("dbghelp.dll", SetLastError = true)]
static extern bool MiniDumpWriteDump(IntPtr process, uint processId, SafeHandle file, uint dumpType, IntPtr exception, IntPtr userStreams, IntPtr callback);

const uint ProcessVmRead = 0x0010;
const uint ProcessQueryInformation = 0x0400;
// MiniDumpWithUnloadedModules | MiniDumpWithProcessThreadData | MiniDumpWithThreadInfo
const uint DumpType = 0x0020 | 0x0100 | 0x1000;

// Writes the dump. Returns null when it is written, otherwise the call that
// failed and the error Windows gave.
public static string Write(uint processId, string path) {
    IntPtr process = OpenProcess(ProcessQueryInformation | ProcessVmRead, false, processId);
    if (process == IntPtr.Zero) {
        return Describe("OpenProcess", Marshal.GetLastWin32Error());
    }
    try {
        using (FileStream file = new FileStream(path, FileMode.Create, FileAccess.ReadWrite, FileShare.None)) {
            if (MiniDumpWriteDump(process, processId, file.SafeFileHandle, DumpType, IntPtr.Zero, IntPtr.Zero, IntPtr.Zero)) {
                return null;
            }
            return Describe("MiniDumpWriteDump", Marshal.GetLastWin32Error());
        }
    } catch (Exception e) {
        // Any failure to create the file, not only IOException and
        // UnauthorizedAccessException: a path Windows PowerShell 5.1's .NET
        // can't take throws NotSupportedException or ArgumentException, and
        // the process would end without a reason file.
        return "creating " + path + " failed: " + e.Message;
    } finally {
        CloseHandle(process);
    }
}

// MiniDumpWriteDump reports a Win32 error as an HRESULT (0x80070057 for 87),
// which the system can't name as it is: the Win32 error inside it can.
static string Describe(string call, int error) {
    uint code = unchecked((uint)error);
    int win32 = (code >> 16) == 0x8007 ? (int)(code & 0xFFFF) : error;
    string message = new System.ComponentModel.Win32Exception(win32).Message.TrimEnd('.', ' ', '\r', '\n');
    return string.Format("{0} failed with error 0x{1:x8}: {2}", call, code, message);
}
'@ -UsingNamespace 'System.IO'
}

$reasonFile = "$Path.error"
Remove-Item -LiteralPath $reasonFile -ErrorAction SilentlyContinue
$failure = [SysPilot.MiniDumper]::Write([uint32] $ProcessId, $Path)
if ($failure) {
    # A dump that stopped half way isn't one.
    Remove-Item -LiteralPath $Path -ErrorAction SilentlyContinue
    Set-Content -LiteralPath $reasonFile -Value $failure -Encoding UTF8
    exit 1
}
