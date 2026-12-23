# The installer repeats some names from the app. Fails when the two differ.
$ErrorActionPreference = 'Stop'
$rust = Get-Content -Raw (Join-Path $PSScriptRoot '../crates/ui/src/shell.rs')
$iss = Get-Content -Raw (Join-Path $PSScriptRoot 'squircast.iss')

function Get-Value($text, $pattern, $what) {
    $m = [regex]::Match($text, $pattern)
    if (-not $m.Success) { throw "$what not found" }
    $m.Groups[1].Value
}
function Get-Define($name) { Get-Value $iss "(?m)^#define $name `"([^`"]*)`"" "#define $name" }

$pairs = @(
    , @('WindowClass', (Get-Value $rust 'WINDOW_CLASS: PCWSTR = w!\("([^"]*)"\)' 'WINDOW_CLASS'))
    , @('MutexName', (Get-Value $rust 'claim\(w!\("([^"]*)"\)\)\s*\{' 'the instance mutex').Replace('\\', '\'))
    , @('RunValue', (Get-Value $rust 'RUN_VALUE: PCWSTR = w!\("([^"]*)"\)' 'RUN_VALUE'))
    , @('WmShell', [string](0x8000 + [int](Get-Value $rust 'WM_SHELL: u32 = WM_APP \+ (\d+)' 'WM_SHELL')))
    , @('CmdQuit', (Get-Value $rust 'CMD_QUIT: usize = (\d+)' 'CMD_QUIT'))
)
$bad = foreach ($p in $pairs) {
    $have = Get-Define $p[0]
    if ($have -cne $p[1]) { "$($p[0]): installer '$have', app '$($p[1])'" }
}
if ($rust -notmatch '--tray' -and -not (Select-String -Path (Join-Path $PSScriptRoot '../crates/*/src/*.rs') -SimpleMatch '--tray' -Quiet)) {
    $bad = @($bad) + 'the app does not handle --tray'
}
if ($bad) { $bad | ForEach-Object { Write-Host $_ }; exit 1 }
'installer and app agree'
