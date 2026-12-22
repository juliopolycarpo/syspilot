# Which WiX toolset package.ps1 builds with, and how it gets it. Dot-source
# this file.

# The WiX version the installer source is written for. Version 5 is the last
# one without the maintenance-fee licence terms of later versions. CI keys its
# cache of the tool on this file.
$wixVersion = '5.0.2'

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

# The path of `wix.exe` in `<ToolRoot>\syspilot-wix\<Version>`, installing that
# version there with the .NET SDK unless the one in it reports it already.
function Install-PinnedWix([string] $Version, [string] $ToolRoot) {
    $tools = Join-Path $ToolRoot "syspilot-wix\$Version"
    $wix = Join-Path $tools 'wix.exe'
    # The directory is kept only if its wix.exe reports the pinned version,
    # which one does unless its install was cut short.
    if ((Get-WixVersion $wix) -eq $Version) { return $wix }
    $dotnet = (Get-Command dotnet -ErrorAction SilentlyContinue).Source
    if (-not $dotnet) {
        $dotnet = Join-Path $env:ProgramFiles 'dotnet\dotnet.exe'
    }
    if (-not (Test-Path -LiteralPath $dotnet)) {
        throw '(wix): expected the WiX toolset or the .NET SDK to install it with | received: neither'
    }
    # dotnet refuses to install over what a broken install left, so it goes
    # first.
    if (Test-Path -LiteralPath $tools) {
        Remove-Item -LiteralPath $tools -Recurse -Force
    }
    # To the host: what dotnet prints is not part of the returned path.
    & $dotnet tool install wix --version $Version --tool-path $tools | Out-Host
    if ($LASTEXITCODE -ne 0) {
        throw "(wix): expected dotnet to install WiX $Version | received: exit code $LASTEXITCODE"
    }
    $wix
}
