# Which WiX toolset package.ps1 builds with. Dot-source this file.

# The version a `wix` executable reports, without the build metadata after a
# `+` ("5.0.2+aa2f1d2d" is "5.0.2"), or $null when it can't be run or exits
# with a code other than 0, as a script or a stale shim on the PATH may.
function Get-WixVersion([string] $Wix) {
    try {
        $text = "$(& $Wix --version 2>$null)"
    } catch {
        return $null
    }
    if ($LASTEXITCODE -ne 0) { return $null }
    $text.Trim().Split('+')[0]
}

# The first `wix` on the PATH that reports `$Version`, or $null. A `wix` of
# another version is passed over, not used: the installer source is written
# for one version, and a machine can hold another (a global tool of a newer
# major version, say) that would stop the build instead of letting the pinned
# install take over.
function Find-PathWix([string] $Version) {
    foreach ($command in @(Get-Command wix -All -CommandType Application -ErrorAction SilentlyContinue)) {
        if ((Get-WixVersion $command.Source) -eq $Version) { return $command.Source }
    }
}
