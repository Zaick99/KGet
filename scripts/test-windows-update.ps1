# Runs a real `kget update` on Windows: starts from this checkout built under an
# older version number, updates it to this fork's latest GitHub release and
# checks the version that ends up installed. It installs and removes KGet on
# the machine and needs an elevated shell (GitHub's windows runners have one):
# run it on CI, not on a computer you use.
#
#   pwsh scripts/test-windows-update.ps1 -OldVersion 1.9.3 `
#       -Kget <kget.exe built as 1.9.3> -KgetGui <kget-gui.exe> -Msi <.msi with both>
#
# Rounds: a standalone kget.exe with kget-gui.exe next to it, and the .msi. Not
# covered: cargo install, which compiles KGet.
#
# GITHUB_TOKEN, if set, is used only to read the latest release.

param(
    [Parameter(Mandatory)] [string] $OldVersion,
    [Parameter(Mandatory)] [string] $Kget,
    [Parameter(Mandatory)] [string] $KgetGui,
    [Parameter(Mandatory)] [string] $Msi
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$Repo = 'Zaick99/KGet'
$Kget = (Resolve-Path $Kget).Path
$KgetGui = (Resolve-Path $KgetGui).Path
$Msi = (Resolve-Path $Msi).Path
$InstallDir = Join-Path $env:ProgramFiles 'KGet'
$Work = Join-Path ([System.IO.Path]::GetTempPath()) "kget-update-test-$PID"
$Failures = 0

function Check([bool] $ok, [string] $what) {
    if ($ok) { Write-Host "ok:     $what" }
    else { Write-Host "FAILED: $what"; $script:Failures++ }
}

# Runs a program and returns its exit code and output. It waits for that
# program only: what `kget update` leaves running in another window is part of
# the test. stdin is an empty file, so there is no terminal to ask.
function Invoke-Program([string] $exe, [string[]] $arguments, [int] $seconds = 300) {
    $out = Join-Path $Work 'stdout.txt'
    $err = Join-Path $Work 'stderr.txt'
    $p = Start-Process $exe -ArgumentList $arguments -PassThru -NoNewWindow `
        -RedirectStandardInput (Join-Path $Work 'empty.txt') `
        -RedirectStandardOutput $out -RedirectStandardError $err
    $null = $p.Handle # without it, ExitCode is empty after the process ends
    if (-not $p.WaitForExit($seconds * 1000)) {
        $p.Kill()
        throw "$exe $($arguments -join ' ') did not end in $seconds s"
    }
    $text = "$(Get-Content -Raw $out)$(Get-Content -Raw $err)".Trim()
    return [pscustomobject]@{ Code = $p.ExitCode; Text = $text }
}

function VersionOf([string] $exe) {
    if (-not (Test-Path $exe)) { return 'missing' }
    $r = Invoke-Program $exe @('--version') 60
    if ($r.Code -ne 0) { return "exit code $($r.Code)" }
    return ($r.Text -split '\s+')[-1]
}

function Invoke-Update([string] $exe, [string[]] $extra = @()) {
    $r = Invoke-Program $exe (@('update') + $extra)
    Write-Host ($r.Text -replace '(?m)^', '    | ')
    return $r
}

function Wait-Until([scriptblock] $done, [int] $seconds) {
    $end = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $end) {
        if (& $done) { return $true }
        Start-Sleep -Seconds 2
    }
    return $false
}

# 1.9.4 of 1.9.4-zaick.1, the part Windows Installer knows.
function Get-Numbers([string] $version) { $version -replace '-.*$', '' }

function KGetEntries {
    @(Get-ChildItem 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall' |
        Get-ItemProperty | Where-Object { $_.DisplayName -eq 'KGet' })
}

# Windows Installer holds this mutex while it installs something.
function Test-MsiBusy {
    $mutex = $null
    if ([System.Threading.Mutex]::TryOpenExisting('Global\_MSIExecute', [ref] $mutex)) {
        $mutex.Dispose()
        return $true
    }
    return $false
}

function Invoke-Msiexec([string[]] $arguments) {
    $log = Join-Path $Work 'msiexec.log'
    $p = Start-Process msiexec.exe -Wait -PassThru `
        -ArgumentList ($arguments + @('/qn', '/norestart', '/l*v', "`"$log`""))
    if ($p.ExitCode -notin 0, 3010) {
        Get-Content $log -Tail 60
        throw "msiexec $($arguments -join ' ') exited with $($p.ExitCode)"
    }
}

# After an update, the installed copy must know how it was installed and that
# there is nothing newer.
function Test-UpToDate([string] $exe, [string] $installedWith) {
    $r = Invoke-Update $exe
    Check ($r.Code -eq 0 -and $r.Text.Contains("KGet $Latest is up to date")) 'a second kget update has nothing to do'
    Check ($r.Text.Contains("Installed with: $installedWith")) "still installed with $installedWith"
}

function Test-Standalone {
    Write-Host '== Standalone'
    $dir = Join-Path $Work 'standalone'
    New-Item -ItemType Directory $dir | Out-Null
    $cli = Join-Path $dir 'kget.exe'
    $gui = Join-Path $dir 'kget-gui.exe'
    Copy-Item $Kget $cli
    Copy-Item $KgetGui $gui
    Check ((VersionOf $cli) -eq $OldVersion) "starts at $OldVersion"
    $before = (Get-FileHash $cli).Hash
    $r = Invoke-Update $cli
    Check ($r.Code -ne 0 -and $r.Text.Contains('--yes')) 'without a terminal it asks for --yes'
    Check ((Get-FileHash $cli).Hash -eq $before) 'and changes nothing'
    $r = Invoke-Update $cli @('--yes')
    Check ($r.Code -eq 0) "kget update exit code $($r.Code)"
    $version = VersionOf $cli
    Check ($version -eq $Latest) "kget is now $version (expected $Latest)"
    $version = VersionOf $gui
    Check ($version -eq $Latest) "kget-gui is now $version (expected $Latest)"
    Test-UpToDate $cli 'a standalone binary'
    $left = @(Get-ChildItem $dir -Force | Where-Object { $_.Name -notin 'kget.exe', 'kget-gui.exe' })
    Check ($left.Count -eq 0) "no old or temporary file left ($($left.Name -join ', '))"
}

function Test-Msi {
    Write-Host '== Windows installer'
    Invoke-Msiexec @('/i', "`"$Msi`"")
    $cli = Join-Path $InstallDir 'kget.exe'
    Check ((VersionOf $cli) -eq $OldVersion) "starts at $OldVersion"
    $r = Invoke-Update $cli
    Check ($r.Code -eq 0) "kget update exit code $($r.Code)"
    Check ($r.Text.Contains('Starting the installer: msiexec')) 'it started the installer'
    # Nothing in Program Files is touched until the installer is done: running
    # kget.exe to ask its version would get in its way.
    $done = Wait-Until {
        $e = KGetEntries
        $e.Count -eq 1 -and $e[0].DisplayVersion -eq (Get-Numbers $Latest) -and -not (Test-MsiBusy)
    } 240
    Check $done "Windows lists KGet $Latest, once"
    if (-not $done) {
        KGetEntries | Format-List DisplayName, DisplayVersion | Out-Host
        Get-Process msiexec -ErrorAction SilentlyContinue | Format-Table Id, StartTime, MainWindowTitle | Out-Host
        Get-WinEvent -ProviderName MsiInstaller -MaxEvents 10 -ErrorAction SilentlyContinue |
            Format-List TimeCreated, Message | Out-Host
    }
    $version = VersionOf $cli
    Check ($version -eq $Latest) "kget is now $version (expected $Latest)"
    $version = VersionOf (Join-Path $InstallDir 'kget-gui.exe')
    Check ($version -eq $Latest) "kget-gui is now $version (expected $Latest)"
    if ($done) { Test-UpToDate $cli 'the Windows installer' }
    foreach ($entry in KGetEntries) { Invoke-Msiexec @('/x', $entry.PSChildName) }
    Check (-not (Test-Path $InstallDir)) 'uninstalled'
}

if (Test-Path $InstallDir) { throw "KGet is already installed in $InstallDir" }
New-Item -ItemType Directory $Work | Out-Null
New-Item -ItemType File (Join-Path $Work 'empty.txt') | Out-Null

# A real update: none of the variables the test suite uses to prevent one.
foreach ($name in 'KGET_TEST', 'KGET_UPDATE_EXE', 'KGET_UPDATE_URL') {
    Remove-Item "Env:$name" -ErrorAction SilentlyContinue
}
$env:KGET_CONFIG_DIR = Join-Path $Work 'config'

$headers = @{ Accept = 'application/vnd.github+json' }
if ($env:GITHUB_TOKEN) { $headers.Authorization = "Bearer $env:GITHUB_TOKEN" }
$answer = Join-Path $Work 'api'
New-Item -ItemType Directory $answer | Out-Null
Invoke-WebRequest "https://api.github.com/repos/$Repo/releases/latest" -Headers $headers `
    -OutFile (Join-Path $answer 'latest.json') -MaximumRetryCount 3 -RetryIntervalSec 5
Remove-Item Env:GITHUB_TOKEN -ErrorAction SilentlyContinue
$Latest = (Get-Content -Raw (Join-Path $answer 'latest.json') | ConvertFrom-Json).tag_name.TrimStart('v')
if ([version] (Get-Numbers $Latest) -le [version] $OldVersion) { throw "the latest release, $Latest, is not newer than $OldVersion" }
Write-Host "Updating $OldVersion to $Latest"

# The runners share addresses, and GitHub allows few anonymous API requests
# from each one. Ask it once the way users do; the rounds read the same answer
# from this machine. The files always come from the GitHub release.
$r = Invoke-Program $Kget @('--check-update') 60
if ($r.Text.Contains('rate limit')) { Write-Host "::warning::GitHub's API limit was reached; the direct check was skipped" }
else { Check ($r.Code -eq 0 -and $r.Text.Contains("KGet $Latest is available")) "asking GitHub directly: $($r.Text)" }

$port = 8765
$server = Start-Process python -PassThru -NoNewWindow `
    -ArgumentList '-m', 'http.server', $port, '--bind', '127.0.0.1', '--directory', "`"$answer`"" `
    -RedirectStandardOutput (Join-Path $Work 'server.txt') -RedirectStandardError (Join-Path $Work 'server-err.txt')
try {
    $env:KGET_UPDATE_URL = "http://127.0.0.1:$port/latest.json"
    $up = Wait-Until { try { $null = Invoke-WebRequest $env:KGET_UPDATE_URL -TimeoutSec 2; $true } catch { $false } } 30
    if (-not $up) { throw 'the local server did not start' }

    Test-Standalone
    Test-Msi
}
finally {
    Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue
}

if ($Failures -gt 0) {
    Write-Host "::error::$Failures check(s) of kget update failed"
    exit 1
}
Write-Host 'All kget update checks passed'
