#Requires -Version 5.1
# Checks that terra works on this machine: boots boxes from the acceptance
# recipes in a private home and drives every feature through the terra CLI.
# Needs only terra, curl and tar. Run alone, it fetches the suite of the release
# terra reports, verified against its SHA256SUMS, and runs that release's copy.
param(
    [string]$Terra = "terra",
    [string]$Suite
)

$ErrorActionPreference = "Stop"
$repo = "terrarium-sh/terrarium"
$isWindowsHost = $env:OS -eq "Windows_NT"
$curl = if ($isWindowsHost) { "curl.exe" } else { "curl" }
$boxes = "probe", "setup-mounts", "setup-workdir", "setup-bad-workdir", "nested-mounts", "overlapping-mounts", "isolated", "offline", "podman", "wireguard", "readonly", "overlay", "bad-bake", "rebuild"

if (Test-Path -LiteralPath $Terra -PathType Leaf) {
    $Terra = (Resolve-Path -LiteralPath $Terra).Path
} else {
    $Terra = (Get-Command $Terra -CommandType Application | Select-Object -First 1).Source
}
if (-not $Suite -and $PSScriptRoot -and (Test-Path -LiteralPath (Join-Path $PSScriptRoot "recipes/probe.yaml"))) {
    $Suite = $PSScriptRoot
}

# A release or git build reports <version>+<hash>; a build outside a git checkout
# reports only the crate version, which names no release.
function Get-TerraVersion {
    $output = & $Terra --version
    if ($LASTEXITCODE -ne 0) { throw "terra --version exited $LASTEXITCODE" }
    $version = ($output -split " ")[1]
    if ($version -match "\+") { $version -replace "\+.*", "" } else { "dev" }
}

# Get-FileHash comes from a module that Windows PowerShell cannot load when it inherits
# PowerShell 7's PSModulePath, so hash with .NET directly.
function Get-Sha256([string]$Path) {
    $stream = [IO.File]::OpenRead($Path)
    try {
        [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($stream)) -replace "-", ""
    } finally {
        $stream.Dispose()
    }
}

# --- Without a suite: hand over to the runner of the release terra reports,
# --- so runner and recipes always match.

if (-not $Suite) {
    $version = Get-TerraVersion
    if ($version -eq "dev") { throw "terra is a development build; pass -Suite <checkout>/acceptance" }
    $download = Join-Path ([IO.Path]::GetTempPath()) ("terraa" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path (Join-Path $download "suite") | Out-Null
    try {
        $base = "https://github.com/$repo/releases/download/v$version"
        $sums = Join-Path $download "SHA256SUMS"
        $archive = Join-Path $download "suite.tar.gz"
        & $curl -fsSL --proto "=https" --tlsv1.2 "$base/SHA256SUMS" -o $sums
        if ($LASTEXITCODE -ne 0) { throw "could not download SHA256SUMS" }
        & $curl -fsSL --proto "=https" --tlsv1.2 "$base/terra-acceptance.tar.gz" -o $archive
        if ($LASTEXITCODE -ne 0) { throw "could not download terra-acceptance.tar.gz" }
        $expected = $null
        foreach ($line in Get-Content -LiteralPath $sums) {
            $fields = $line -split '\s+'
            if ($fields[-1] -eq "terra-acceptance.tar.gz") { $expected = $fields[0] }
        }
        if (-not $expected -or (Get-Sha256 $archive) -ne $expected) {
            throw "terra-acceptance.tar.gz does not match the v$version SHA256SUMS - not running it"
        }
        tar -xzf $archive -C (Join-Path $download "suite")
        if ($LASTEXITCODE -ne 0) { throw "could not extract terra-acceptance.tar.gz" }
        & (Join-Path $download "suite/run.ps1") -Terra $Terra
        $status = $LASTEXITCODE
    } finally {
        Remove-Item -Recurse -Force -LiteralPath $download
    }
    exit $status
}

# --- A private home and project, removed again unless a step fails.

# Short names: box control sockets under TEMP must fit the local-socket path limit.
$work = Join-Path ([IO.Path]::GetTempPath()) ("terraa" + [guid]::NewGuid().ToString("N").Substring(0, 8))
$project = Join-Path $work "project"
$log = Join-Path $work "step.log"
$step = $null
$stepWatch = $null
$results = New-Object System.Collections.Generic.List[object]
$suiteWatch = [Diagnostics.Stopwatch]::StartNew()
New-Item -ItemType Directory -Path (Join-Path $work "h") | Out-Null
$savedHome = $env:HOME
$savedProfile = $env:USERPROFILE
$env:HOME = Join-Path $work "h"
$env:USERPROFILE = $env:HOME

# --- Step helpers. Every command's output goes to the step log, which is
# --- printed when the step fails. Terra arguments are explicit arrays so
# --- PowerShell never takes `--` or a flag for its own.

function Start-Step($Name) {
    $script:step = $Name
    $script:stepWatch = [Diagnostics.Stopwatch]::StartNew()
    Write-Host ("{0,-58} " -f $Name) -NoNewline
    Set-Content -LiteralPath $log -Value $null
}

function Complete-Step {
    Write-Host "ok"
    Add-StepResult "ok"
}

function Add-StepResult($Result) {
    $results.Add([pscustomobject]@{ Result = $Result; Seconds = [int][math]::Floor($stepWatch.Elapsed.TotalSeconds); Name = $step })
    $script:stepWatch = $null
}

function Format-Duration([int]$Seconds) {
    if ($Seconds -ge 60) { "{0}m{1:d2}s" -f [math]::Floor($Seconds / 60), ($Seconds % 60) } else { "${Seconds}s" }
}

function Write-Summary {
    Write-Host ""
    foreach ($result in $results) {
        $status = "  {0,-4}" -f $result.Result
        if ($env:NO_COLOR) {
            Write-Host $status -NoNewline
        } else {
            Write-Host $status -NoNewline -ForegroundColor $(if ($result.Result -eq "ok") { "Green" } else { "Red" })
        }
        Write-Host (" {0,6}  {1}" -f (Format-Duration $result.Seconds), $result.Name)
    }
    $failed = @($results | Where-Object { $_.Result -ne "ok" }).Count
    Write-Host ("  {0} passed, {1} failed in {2}" -f ($results.Count - $failed), $failed, (Format-Duration ([math]::Floor($suiteWatch.Elapsed.TotalSeconds))))
}

function Write-Note($Text) {
    Add-Content -LiteralPath $log -Value $Text
}

function Get-TerraOutput([string[]]$Arguments, [int]$ExitCode = 0, [switch]$Fails, [switch]$StdoutOnly) {
    # Windows PowerShell 5.1, which CI runs this script under, splits a native argument at embedded double quotes; PowerShell 7 does not, so the suite writes every argument quote-free.
    $quoted = @($Arguments | Where-Object { $_.Contains('"') })
    if ($quoted.Count -gt 0) { throw "Windows PowerShell would split terra argument $($quoted[0]); write it without double quotes" }
    $ErrorActionPreference = "Continue"
    # A console on stdin would make terra prompt instead of refusing, as it does in CI.
    $lines = $null | & $Terra @Arguments 2>&1
    $status = $LASTEXITCODE
    $output = ($lines | ForEach-Object { "$_" }) -join "`n"
    Write-Note $output
    if ($Fails) {
        if ($status -eq 0) { throw "terra $($Arguments -join ' ') succeeded" }
    } elseif ($status -ne $ExitCode) {
        throw "terra $($Arguments -join ' ') exited $status, expected $ExitCode"
    }
    if ($StdoutOnly) {
        ($lines | Where-Object { $_ -isnot [System.Management.Automation.ErrorRecord] }) -join "`n"
    } else {
        $output
    }
}

function Invoke-Terra([string[]]$Arguments, [int]$ExitCode = 0) {
    Get-TerraOutput $Arguments -ExitCode $ExitCode | Out-Null
}

function Invoke-GuestCheck([string]$Script, [string[]]$Flags = @()) {
    Invoke-Terra (@("probe", "exec", "--no-tty") + $Flags + @("--", "sh", "-e", "/suite/guest/$Script"))
}

function Assert-Equal($Actual, $Expected) {
    if ("$Actual".Trim() -ne $Expected) {
        Write-Note "expected '$Expected', got '$Actual'"
        throw "unexpected output"
    }
}

function Assert-Contains($Text, $Needle) {
    if (-not "$Text".Contains($Needle)) {
        Write-Note "expected output containing '$Needle'"
        throw "unexpected output"
    }
}

function Assert-Listed($Name, $State) {
    Assert-Contains (Get-TerraOutput @("ls", "--state", $State, "--quiet")) $Name
}

function Assert-Unlisted($Name) {
    if ((Get-TerraOutput @("ls", "--quiet")) -split "`n" -contains $Name) { throw "$Name is still listed" }
}

function Read-Text($Path) {
    [IO.File]::ReadAllText((Join-Path $project $Path))
}

function Write-Text($Path, $Text) {
    [IO.File]::WriteAllText((Join-Path $project $Path), $Text)
}

function Get-FileSha256($Path) {
    Get-Sha256 (Join-Path $project $Path)
}

function Read-Http($Port, $Retries) {
    $ErrorActionPreference = "Continue"
    for ($attempt = 0; ; $attempt++) {
        $response = (& $curl -fsS --max-time 5 "http://127.0.0.1:$Port/" 2>&1 | ForEach-Object { "$_" }) -join "`n"
        if ($LASTEXITCODE -eq 0) { return $response }
        Write-Note $response
        if ($attempt -ge $Retries) { throw "could not read HTTP response from port $Port" }
        Start-Sleep -Seconds 1
    }
}

# --- Steps.

$passed = $false
Push-Location
try {
    Start-Step "terra runs"
    $version = Get-TerraVersion
    Complete-Step

    New-Item -ItemType Directory -Path $project, (Join-Path $project "work"), (Join-Path $project "readonly"), (Join-Path $project "setup-work") | Out-Null
    Copy-Item -Recurse -LiteralPath $Suite -Destination (Join-Path $project "suite")
    Set-Location -LiteralPath $project
    Write-Text "work/host" "HOST_SEED"
    Write-Text "work/host-update" "INITIAL"
    Write-Text "readonly/seed" "READ_ONLY"
    Write-Text "work/host-run" "#!/bin/sh`necho HOST_EXECUTABLE`n"
    if (-not $isWindowsHost) {
        chmod 755 (Join-Path $project "work/host-run")
        if ($LASTEXITCODE -ne 0) { throw "could not make work/host-run executable" }
    }
    # Below every OS's ephemeral range, so no outgoing connection already holds the port.
    $allowedPort = Get-Random -Minimum 20000 -Maximum 32000
    $deniedPort = $allowedPort + 1
    $podmanPort = $allowedPort + 2
    $wireguardPort = $allowedPort + 3
    $wireguardDeniedPort = $allowedPort + 4
    $setupPort = $allowedPort + 5
    foreach ($recipe in $boxes) {
        $text = (Read-Text "suite/recipes/$recipe.yaml") `
            -replace "\{allowed_port\}", $allowedPort `
            -replace "\{denied_port\}", $deniedPort `
            -replace "\{podman_port\}", $podmanPort `
            -replace "\{setup_port\}", $setupPort `
            -replace "\{wireguard_port\}", $wireguardPort `
            -replace "\{wireguard_denied_port\}", $wireguardDeniedPort
        Write-Text "$recipe.yaml" $text
    }

    Start-Step "setup bakes only the reviewed recipe, and asks before it replaces the root"
    $refused = Get-TerraOutput @("./probe.yaml", "setup", "--dry-run") -Fails
    if ($refused -notmatch '(?s).*--trust-recipe=([0-9a-f]{64})') { throw "the refusal printed no hash" }
    $hash = $Matches[1]
    $probe = Join-Path $project "probe.yaml"
    $reviewed = Join-Path $project "probe.reviewed"
    Copy-Item -LiteralPath $probe -Destination $reviewed
    [IO.File]::AppendAllText($probe, "components:`n  memory_mib: 32`n")
    Assert-Contains (Get-TerraOutput @("./probe.yaml", "setup", "--trust-recipe=$hash") -Fails) "another review"
    Move-Item -Force -LiteralPath $reviewed -Destination $probe
    Assert-Contains (Get-TerraOutput @("./probe.yaml", "setup", "--trust-recipe=$hash")) "BAKE_OK"
    Assert-Contains (Get-TerraOutput @("probe", "setup") -Fails) "--trust-recipe"
    Assert-Listed "probe" "stopped"
    Complete-Step

    Start-Step "show prints the hash setup asserts"
    $shown = Get-TerraOutput @("probe", "show", "--json") -StdoutOnly | ConvertFrom-Json
    Assert-Equal $shown.recipe.env.RECIPE_ENV "recipe-value"
    $pinned = $shown.review_hash
    Assert-Contains (Get-TerraOutput @("probe", "setup", "--dry-run", "--trust-recipe=$pinned")) $pinned
    Assert-Contains (Get-TerraOutput @("probe", "setup", "--dry-run", "--trust-recipe=$pinned")) "would rebuild"
    Assert-Listed "probe" "stopped"
    Assert-Contains (Get-TerraOutput @("probe", "setup", "--dry-run", "--trust-recipe=$('0' * 64)") -Fails) "another review"
    Complete-Step

    Start-Step "setup refuses an env_file a writable mount reaches"
    New-Item -ItemType Directory -Path (Join-Path $project "env-share") | Out-Null
    Write-Text "env-share/box.env" "A=1`n"
    Write-Text "env-file.yaml" "env_file: ./env-share/box.env`nworkload:`n  mounts: [./env-share:/work:rw]`n"
    Assert-Contains (Get-TerraOutput @("./env-file.yaml", "setup", "--dry-run", "--trust-recipe") -Fails) "inside the writable mount"
    Complete-Step

    Start-Step "setup mounts: read-write, read-only, phase isolation"
    Write-Text "work/runtime-only-seed" "RUNTIME_ONLY"
    Assert-Contains (Get-TerraOutput @("./setup-mounts.yaml", "setup", "--trust-recipe")) "SETUP_MOUNTS_OK"
    if (Test-Path -LiteralPath (Join-Path $project "suite/forbidden")) { throw "a read-only setup mount accepted a write" }
    Assert-Equal (Read-Text "setup-work/setup-result") "SETUP_WROTE"
    Invoke-Terra @("setup-mounts", "-d")
    Invoke-Terra @("setup-mounts", "exec", "--no-tty", "--", "sh", "-ec",
        'for i in $(seq 1 30); do [ -s /work/runtime-result ] && break; sleep 1; done; grep -qx RUNTIME_WROTE /work/runtime-result; test ! -e /work/guest/namespaces.sh; test ! -e /setup-only/setup-result; grep -qx SETUP_COPY /setup-output')
    Assert-Equal (Read-Text "work/on-start") "ON_START"
    Assert-Equal (Read-Text "work/daemon") "DAEMON"
    Invoke-Terra @("setup-mounts", "stop")
    Assert-Equal (Read-Text "work/pre-stop") "PRE_STOP"
    Move-Item -LiteralPath (Join-Path $project "setup-work") -Destination (Join-Path $work "previous-setup-work")
    $shown = Get-TerraOutput @("setup-mounts", "show", "--json") -StdoutOnly | ConvertFrom-Json
    if ($shown.recipe.setup.mounts -cnotcontains "./suite:/work:ro") { throw "expected a read-only setup mount ./suite:/work:ro" }
    Complete-Step

    Start-Step "storage import defers setup sources and local approval"
    $setupArtifact = Join-Path $work "setup-mounts.terra"
    Invoke-Terra @("setup-mounts", "storage", "export", $setupArtifact)
    Invoke-Terra @("setup-mounts", "storage", "import", "--trust-recipe", $setupArtifact)
    Invoke-Terra @("setup-mounts", "reconfigure")
    Invoke-Terra @("setup-mounts", "-d")
    Invoke-Terra @("setup-mounts", "exec", "--no-tty", "--", "sh", "-ec", 'grep -qx SETUP_COPY /setup-output')
    Invoke-Terra @("setup-mounts", "stop")
    New-Item -ItemType Directory -Path (Join-Path $project "setup-work") | Out-Null
    $refused = Get-TerraOutput @("setup-mounts", "setup") -Fails
    Assert-Contains $refused "no setup approval is recorded"
    Assert-Contains $refused "--trust-recipe"
    Assert-Contains (Get-TerraOutput @("setup-mounts", "setup", "--trust-recipe")) "SETUP_MOUNTS_OK"
    Complete-Step

    Start-Step "setup workdirs: created in the root, and a file is refused"
    Invoke-Terra @("./setup-workdir.yaml", "setup", "--trust-recipe")
    Assert-Contains (Get-TerraOutput @("setup-workdir", "--foreground")) "SETUP_WORKDIR_OK"
    $failed = Get-TerraOutput @("./setup-bad-workdir.yaml", "setup", "--trust-recipe") -Fails
    Assert-Contains $failed "terra-agent: setup failed: creating setup workdir /etc/passwd"
    Assert-Contains $failed "setup failed - fix the recipe"
    Assert-Listed "setup-bad-workdir" "needs_setup"
    Complete-Step

    Start-Step "terra.yaml vars give boxes of one recipe their own values"
    $varsProject = Join-Path $work "vars"
    New-Item -ItemType Directory -Path $varsProject | Out-Null
    Copy-Item -LiteralPath (Join-Path $project "suite/recipes/vars.yaml") -Destination (Join-Path $varsProject "box.yaml")
    [IO.File]::WriteAllText((Join-Path $varsProject "terra.yaml"),
        "boxes:`n  small: ./box.yaml`n  big: {recipe: ./box.yaml, vars: {cpus: 2, greeting: big}}`n")
    $varsShown = Get-TerraOutput @("--project", $varsProject, "small", "show", "--json")
    Assert-Contains $varsShown '"cpus": 1'
    Assert-Contains $varsShown '"echo VARS_SPREAD"'
    Assert-Contains $varsShown '"echo VARS_AFTER"'
    Invoke-Terra @("--project", $varsProject, "big", "setup", "--trust-recipe")
    Assert-Contains (Get-TerraOutput @("--project", $varsProject, "big", "--foreground")) "VARS_OK 2 big"
    Complete-Step

    Start-Step "a project with terra.yaml refuses a recipe path"
    $failed = Get-TerraOutput @("--project", $varsProject, "./box.yaml", "setup") -Fails
    Assert-Contains $failed "names this project's boxes (big, small)"
    Complete-Step

    Start-Step "nested mount targets are refused before setup"
    $failed = Get-TerraOutput @("./nested-mounts.yaml", "setup", "--trust-recipe") -Fails
    Assert-Contains $failed "overlap in setup"
    Assert-Contains $failed "mount at separate paths"
    Assert-Unlisted "nested-mounts"
    Complete-Step

    Start-Step "overlapping mount host directories are refused before setup"
    $failed = Get-TerraOutput @("./overlapping-mounts.yaml", "setup", "--trust-recipe") -Fails
    Assert-Contains $failed "overlap on the host"
    Assert-Contains $failed "Mount separate host directories"
    Assert-Unlisted "overlapping-mounts"
    Complete-Step

    Start-Step "a detached box runs on_start commands, daemons and its workload"
    Invoke-Terra @("probe", "-d")
    Invoke-GuestCheck "exercise-ready.sh"
    Assert-Equal (Read-Text "work/ready") "recipe-value"
    Assert-Listed "probe" "running"
    Complete-Step

    Start-Step "exec: user, root, hostname, env, workdir, status, streams"
    Assert-Equal (Get-TerraOutput @("probe", "exec", "--no-tty", "--", "id", "-u")) "1000"
    Assert-Equal (Get-TerraOutput @("probe", "exec", "--no-tty", "--root", "--", "id", "-u")) "0"
    Assert-Equal (Get-TerraOutput @("probe", "exec", "--no-tty", "--", "hostname")) "probe"
    Invoke-Terra @("probe", "exec", "--no-tty", "--env", "PROBE=exec-value", "--workdir", "/tmp", "--",
        "sh", "-ec", 'test $PROBE = exec-value; current_workdir=$(pwd); test $current_workdir = /tmp')
    Invoke-Terra @("probe", "exec", "--no-tty", "--", "sh", "-c", "exit 7") -ExitCode 7
    $ErrorActionPreference = "Continue"
    $stdout = (& $Terra probe exec --no-tty "--" sh -c 'echo out; echo err >&2' 2>$null) -join "`n"
    $ErrorActionPreference = "Stop"
    if ($LASTEXITCODE -ne 0) { throw "exec stream check exited $LASTEXITCODE" }
    Assert-Equal $stdout "out"
    Assert-Contains (Get-TerraOutput @("probe", "exec", "--no-tty", "--", "sh", "-c", 'echo out; echo err >&2')) "err"
    Assert-Contains (Get-TerraOutput @("probe", "exec", "--tty", "--",
        "sh", "-ec", 'test -t 0; test -t 1; echo TTY_OK')) "TTY_OK"
    Complete-Step

    Start-Step "the guest runs containers: namespaces, cgroups, overlayfs"
    Invoke-Terra @("probe", "exec", "--no-tty", "--root", "--", "sh", "-c", "echo ROOT_WRITE > /etc/workload-probe")
    Invoke-GuestCheck "namespaces.sh"
    Invoke-GuestCheck "overlay.sh" @("--root")
    Complete-Step

    Start-Step "the guest gets no hardware virtualization"
    Invoke-GuestCheck "no-virtualization.sh" @("--root")
    Complete-Step

    Start-Step "shares: read-write, read-only, links"
    Invoke-GuestCheck "shares.sh"
    Write-Text "work/host-update" "LIVE_UPDATE"
    Invoke-GuestCheck "host-update.sh"
    Assert-Equal (Get-TerraOutput @("probe", "exec", "--no-tty", "--", "/work/host-run")) "HOST_EXECUTABLE"
    Assert-Equal (Read-Text "work/host") "linked"
    Assert-Equal (Read-Text "work/after") "renamed"
    Assert-Equal ((Get-ChildItem -Force -LiteralPath (Join-Path $project "readonly")).Name -join " ") "seed"
    Invoke-GuestCheck "shares-persisted.sh"
    Complete-Step

    Start-Step "put and get copy one file each way"
    $payload = New-Object byte[] 65536
    (New-Object Random).NextBytes($payload)
    [IO.File]::WriteAllBytes((Join-Path $project "put-source.bin"), $payload)
    Invoke-Terra @("probe", "put", "./put-source.bin", "/tmp/")
    Invoke-Terra @("probe", "exec", "--no-tty", "--", "sh", "-ec", 'test $(stat -c %a:%u /tmp/put-source.bin) = 644:$(id -u)')
    Invoke-Terra @("probe", "put", "--root", "./put-source.bin", "/tmp/root-copy.bin")
    Invoke-Terra @("probe", "exec", "--no-tty", "--", "sh", "-ec", 'test $(stat -c %u /tmp/root-copy.bin) = 0')
    Invoke-Terra @("probe", "put", "./put-source.bin", "/tmp/root-copy.bin") -ExitCode 1
    Invoke-Terra @("probe", "exec", "--root", "--no-tty", "--", "sh", "-ec", 'umask 077; printf secret > /tmp/root-secret')
    Invoke-Terra @("probe", "get", "/tmp/root-secret", "./got-secret") -ExitCode 1
    Invoke-Terra @("probe", "get", "--root", "/tmp/root-secret", "./got-secret")
    Assert-Equal (Read-Text "got-secret") "secret"
    New-Item -ItemType Directory -Path (Join-Path $project "got") | Out-Null
    Invoke-Terra @("probe", "get", "/tmp/put-source.bin", "./got/")
    Assert-Equal (Get-FileSha256 "got/put-source.bin") (Get-FileSha256 "put-source.bin")
    Invoke-Terra @("probe", "exec", "--no-tty", "--", "ln", "-s", "/tmp/put-source.bin", "/tmp/put-link")
    Invoke-Terra @("probe", "put", "./put-source.bin", "/tmp/put-link") -ExitCode 1
    Invoke-Terra @("probe", "exec", "--no-tty", "--", "test", "-L", "/tmp/put-link")
    Complete-Step

    Start-Step "network: published ports, allowlist, local DNS, denial"
    Assert-Equal (Read-Http $allowedPort 60) "GUEST_NETWORK"
    Assert-Equal (Read-Http $deniedPort 0) "DENIED_ROUTE"
    Assert-Contains (Get-TerraOutput @("probe", "exec", "--no-tty",
        "--env", "ALLOWED_PORT=$allowedPort", "--env", "DENIED_PORT=$deniedPort",
        "--", "sh", "-e", "/suite/guest/network.sh")) "NETWORK_OK"
    Complete-Step

    Start-Step "network: setup and workload follow their own allowlists"
    $setupOutput = Get-TerraOutput @("./isolated.yaml", "setup", "--trust-recipe")
    Assert-Contains $setupOutput "SETUP_REACHED"
    Assert-Contains $setupOutput "SETUP_PUBLISHED"
    Assert-Contains (Get-TerraOutput @("isolated", "--foreground")) "ISOLATED_OK"
    Complete-Step

    Start-Step "network: a box with networking off keeps loopback"
    Invoke-Terra @("./offline.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("offline", "-d")
    Assert-Contains (Get-TerraOutput @("offline", "exec", "--no-tty", "--",
        "sh", "-e", "/suite/guest/local-only.sh")) "LOCAL_ONLY_OK"
    Invoke-Terra @("offline", "stop")
    Assert-Listed "offline" "stopped"
    Complete-Step

    Start-Step "network: podman's published port reaches the host"
    Invoke-Terra @("./podman.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("podman", "-d")
    Invoke-Terra @("podman", "exec", "--no-tty", "--", "sh", "-e", "/suite/guest/podman-publish.sh")
    Assert-Equal (Read-Http $podmanPort 30) "CONTAINER_NETWORK"
    Invoke-Terra @("podman", "stop")
    Complete-Step

    Start-Step "network: wireguard-go encrypts IPv4 and IPv6 through direct UDP sockets"
    Invoke-Terra @("./wireguard.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("wireguard", "-d")
    Assert-Contains (Get-TerraOutput @("wireguard", "exec", "--no-tty", "--",
        "sh", "-e", "/suite/guest/wireguard.sh")) "WIREGUARD_UNPRIVILEGED_OK"
    Assert-Contains (Get-TerraOutput @("wireguard", "exec", "--no-tty", "--root", "--",
        "sh", "-e", "/suite/guest/wireguard.sh", "$wireguardPort", "$wireguardDeniedPort")) "WIREGUARD_OK"
    Invoke-Terra @("wireguard", "stop")
    Complete-Step

    Start-Step "a read-only root prepares workdirs and refuses writes; boot-lifetime volumes start empty"
    Invoke-Terra @("./readonly.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("readonly", "-d")
    Assert-Equal (Get-TerraOutput @("readonly", "exec", "--no-tty", "--", "pwd")) "/prepared/deep"
    Assert-Contains (Get-TerraOutput @("readonly", "exec", "--no-tty", "--root", "--",
        "sh", "-c", "touch /etc/probe 2>&1; true")) "Read-only file system"
    Invoke-Terra @("readonly", "exec", "--no-tty", "--",
        "sh", "-ec", "echo KEPT > /kept/value; echo GONE > /scratch/value")
    Invoke-Terra @("readonly", "stop")
    Invoke-Terra @("readonly", "-d")
    Assert-Equal (Get-TerraOutput @("readonly", "exec", "--no-tty", "--", "pwd")) "/prepared/deep"
    Assert-Equal (Get-TerraOutput @("readonly", "exec", "--no-tty", "--", "cat", "/kept/value")) "KEPT"
    Invoke-Terra @("readonly", "exec", "--no-tty", "--", "sh", "-ec", "test ! -e /scratch/value")
    Invoke-Terra @("readonly", "stop")
    Complete-Step

    Start-Step "a dropped volume retains its data through setup"
    $originalReadonlyRecipe = Read-Text "readonly.yaml"
    Write-Text "readonly.yaml" ($originalReadonlyRecipe -creplace '(?m)^  - [{]name: kept,[^\r\n]*\r?\n', '')
    Invoke-Terra @("./readonly.yaml", "setup", "--trust-recipe")
    $storage = Get-TerraOutput @("readonly", "storage", "show", "--json") -StdoutOnly | ConvertFrom-Json
    $keptImage = $storage.images | Where-Object { $_.name -ceq "vol-kept.img" }
    if ($keptImage.is_unused -ne $true) { throw "expected vol-kept.img to be unused" }
    Write-Text "readonly.yaml" $originalReadonlyRecipe
    Invoke-Terra @("./readonly.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("readonly", "-d")
    Assert-Equal (Get-TerraOutput @("readonly", "exec", "--no-tty", "--", "cat", "/kept/value")) "KEPT"
    Invoke-Terra @("readonly", "stop")
    Complete-Step

    Start-Step "a rootfs overlay makes a read-only root writable for one boot"
    Invoke-Terra @("./overlay.yaml", "setup", "--trust-recipe")
    Invoke-Terra @("overlay", "-d")
    Invoke-Terra @("overlay", "exec", "--no-tty", "--root", "--", "sh", "-ec", "echo CHANGED > /etc/overlay-probe")
    Assert-Equal (Get-TerraOutput @("overlay", "exec", "--no-tty", "--", "cat", "/etc/overlay-probe")) "CHANGED"
    Invoke-Terra @("overlay", "stop")
    Invoke-Terra @("overlay", "-d")
    Invoke-Terra @("overlay", "exec", "--no-tty", "--", "sh", "-ec", "test ! -e /etc/overlay-probe")
    Invoke-Terra @("overlay", "stop")
    Complete-Step

    Start-Step "stop runs pre_stop and keeps the box"
    Invoke-Terra @("probe", "stop")
    Assert-Listed "probe" "stopped"
    Assert-Equal ((Read-Text "work/hooks") -replace "`r", "" -replace "`n", " ") "start stop"
    Complete-Step

    Start-Step "storage: inspect, export, persist, import"
    $storage = Get-TerraOutput @("probe", "storage", "show", "--json")
    Assert-Contains $storage "rootfs.img"
    Assert-Contains $storage "vol-data.img"
    $exported = Join-Path $work "storage.terra"
    Invoke-Terra @("probe", "storage", "export", $exported)
    if ((Get-Item -LiteralPath $exported).Length -eq 0) { throw "empty storage export" }
    Invoke-Terra @("probe", "storage", "prune")
    Invoke-Terra @("probe", "-d")
    Assert-Contains (Get-TerraOutput @("probe", "exec", "--no-tty", "--root", "--", "sh", "-e", "/suite/guest/storage-restart.sh")) "RESTART_OK"
    Invoke-Terra @("probe", "stop")
    Assert-Equal ((Read-Text "work/hooks") -replace "`r", "" -replace "`n", " ") "start stop start stop"
    $refused = Get-TerraOutput @("probe", "storage", "import", $exported) -Fails
    Assert-Contains $refused "gate.test"
    Assert-Contains $refused "--trust-recipe"
    Invoke-Terra @("probe", "storage", "import", "--trust-recipe", $exported)
    Invoke-Terra @("probe", "-d")
    Assert-Contains (Get-TerraOutput @("probe", "exec", "--no-tty", "--",
        "sh", "-ec", 'test $(cat /data/value) = PERSISTED; echo RESTORED_OK')) "RESTORED_OK"
    Invoke-Terra @("probe", "stop")
    $imported = Join-Path $work "imported"
    New-Item -ItemType Directory -Path $imported, (Join-Path $imported "work"), (Join-Path $imported "readonly") | Out-Null
    Copy-Item -Recurse -LiteralPath (Join-Path $project "suite") -Destination (Join-Path $imported "suite")
    Invoke-Terra @("--project", $imported, "probe", "storage", "import", "--trust-recipe", $exported)
    Assert-Contains (Get-TerraOutput @("--project", $imported, "ls", "--state", "stopped", "--quiet")) "probe"
    Invoke-Terra @("--project", $imported, "probe", "-d")
    Assert-Contains (Get-TerraOutput @("--project", $imported, "probe", "exec", "--no-tty", "--",
        "sh", "-ec", 'test $(cat /data/value) = PERSISTED; echo RESTORED_OK')) "RESTORED_OK"
    Invoke-Terra @("--project", $imported, "probe", "stop")
    Complete-Step

    Start-Step "logs show host and guest diagnostics"
    Invoke-Terra @("probe", "logs", "--tail", "20")
    Invoke-Terra @("probe", "logs", "--diagnostics", "--tail", "20")
    Complete-Step

    Start-Step "a failing bake fails setup and is diagnosable"
    Assert-Contains (Get-TerraOutput @("./bad-bake.yaml", "setup", "--trust-recipe") -Fails) "FAILED_BAKE"
    Assert-Contains (Get-TerraOutput @("bad-bake", "logs", "--diagnostics")) "init failed"
    Assert-Listed "bad-bake" "needs_setup"
    Complete-Step

    Start-Step "setup --timeout stops a setup that hangs"
    Write-Text "bad-bake.yaml" ((Read-Text "bad-bake.yaml") -replace "exit 9", "sleep 600")
    $late = Get-TerraOutput @("./bad-bake.yaml", "setup", "--trust-recipe", "--timeout", "15s") -Fails
    Assert-Contains $late "did not finish within --timeout 15s"
    if ($late.Contains("host log:")) {
        throw "the timeout printed terra's internal logs"
    }
    Assert-Listed "bad-bake" "needs_setup"
    Complete-Step

    Start-Step "reconfigure applies run-time changes in place and refuses setup changes"
    Assert-Contains (Get-TerraOutput @("./rebuild.yaml", "setup", "--trust-recipe")) "BAKED_ONE"
    Invoke-Terra @("rebuild", "-d")
    Invoke-Terra @("rebuild", "exec", "--no-tty", "--",
        "sh", "-ec", 'echo KEPT > /data/value; echo KEPT > /cache/value; echo KEPT > ~/value')
    Invoke-Terra @("rebuild", "stop")
    Write-Text "rebuild.yaml" ((Read-Text "rebuild.yaml") -replace "(?m)^hw: .*", "hw: {cpus: 2, mem_mib: 512, rootfs_mib: 1024}" -replace "size_mib: 8", "size_mib: 64")
    Assert-Contains (Get-TerraOutput @("./rebuild.yaml", "reconfigure") -Fails) "--trust-recipe"
    Invoke-Terra @("./rebuild.yaml", "reconfigure", "--trust-recipe")
    Invoke-Terra @("rebuild", "-d")
    Invoke-Terra @("rebuild", "exec", "--no-tty", "--", "sh", "-ec",
        'test $(nproc) = 2; set -- $(grep MemTotal /proc/meminfo); test $2 -gt 262144; set -- $(df -m / | tail -n 1); test $2 -gt 600; set -- $(df -m /data | tail -n 1); test $2 -gt 40; set -- $(df -m /cache | tail -n 1); test $2 -gt 40; grep -qx KEPT /data/value; grep -qx KEPT /cache/value; grep -qx KEPT ~/value')
    Invoke-Terra @("rebuild", "stop")
    Write-Text "rebuild.yaml" ((Read-Text "rebuild.yaml") -replace "BAKED_ONE", "BAKED_TWO")
    Assert-Contains (Get-TerraOutput @("./rebuild.yaml", "reconfigure", "--trust-recipe") -Fails) '`setup.run` changed - run `terra ./rebuild.yaml setup`'
    Assert-Listed "rebuild" "stopped"
    Complete-Step

    Start-Step "setup starts from scratch: it empties setup volumes and keeps box volumes"
    $setupOutput = Get-TerraOutput @("./rebuild.yaml", "setup", "--trust-recipe")
    Assert-Contains $setupOutput "deletes the data in these volumes: cache."
    Assert-Contains $setupOutput "BAKED_TWO"
    Invoke-Terra @("rebuild", "-d")
    Invoke-Terra @("rebuild", "exec", "--no-tty", "--",
        "sh", "-ec", 'grep -qx KEPT /data/value; test ! -e /cache/value; test ! -e ~/value')
    Invoke-Terra @("rebuild", "stop")
    Complete-Step

    Start-Step "a failed setup leaves a finished box in need of setup"
    Write-Text "rebuild.yaml" ((Read-Text "rebuild.yaml") -replace "echo BAKED_TWO", "exit 9")
    $failed = Get-TerraOutput @("./rebuild.yaml", "setup", "--trust-recipe") -Fails
    Assert-Contains $failed "setup failed - fix the recipe"
    Assert-Contains $failed '`terra ./rebuild.yaml setup`'
    Assert-Listed "rebuild" "needs_setup"
    Assert-Contains (Get-TerraOutput @("rebuild", "-d") -Fails) "is not set up"
    Assert-Contains (Get-TerraOutput @("rebuild", "setup", "--dry-run")) "deletes the data in these volumes: cache"
    Write-Text "rebuild.yaml" ((Read-Text "rebuild.yaml") -replace "exit 9", "echo BAKED_THREE")
    Assert-Contains (Get-TerraOutput @("./rebuild.yaml", "setup", "--trust-recipe")) "BAKED_THREE"
    Complete-Step

    Start-Step "a foreground workload's exit status is terra's"
    Write-Text "rebuild.yaml" ((Read-Text "rebuild.yaml") -replace "exec sleep 600", "exit 7")
    Invoke-Terra @("./rebuild.yaml", "reconfigure", "--trust-recipe")
    Invoke-Terra @("rebuild", "--foreground") -ExitCode 7
    Complete-Step

    Start-Step "prune removes boxes whose project is gone, and only those"
    foreach ($goneBox in @("leftover", "stray")) {
        $goneProject = Join-Path $work $goneBox
        New-Item -ItemType Directory -Path $goneProject | Out-Null
        Set-Content -LiteralPath (Join-Path $goneProject "$goneBox.yaml") -Value "setup: {network: {enabled: false}}"
        Invoke-Terra @("--project", $goneProject, (Join-Path $goneProject "$goneBox.yaml"), "setup", "--trust-recipe")
        Remove-Item -LiteralPath $goneProject -Recurse -Force
    }
    $before = (Get-TerraOutput @("ls", "--all", "--tsv")) -split "`n"
    Assert-Contains ($before -join "`n") "gone`tleftover`t"
    Assert-Contains ($before -join "`n") "gone`tstray`t"
    Invoke-Terra @("--project", (Join-Path $work "leftover"), "prune", "--yes")
    $expected = @($before | Where-Object { -not $_.Contains("`tleftover`t") })
    Assert-Equal (Get-TerraOutput @("ls", "--all", "--tsv")) ($expected -join "`n").Trim()
    Invoke-Terra @("prune", "--yes")
    $expected = @($expected | Where-Object { -not $_.Contains("`tstray`t") })
    Assert-Equal (Get-TerraOutput @("ls", "--all", "--tsv")) ($expected -join "`n").Trim()
    Complete-Step

    Start-Step "rm discards the box, --purge forgets it"
    Invoke-Terra @("probe", "rm")
    Assert-Listed "probe" "not_created"
    Invoke-Terra @("probe", "rm", "--purge")
    Assert-Unlisted "probe"
    Complete-Step

    Write-Host "terra $version works on this machine"
    $passed = $true
} catch {
    if ($stepWatch) { Add-StepResult "FAIL" }
    Write-Host "FAIL"
    Write-Host "$step failed: $_"
    if (Test-Path -LiteralPath $log) {
        Get-Content -LiteralPath $log | ForEach-Object { Write-Host "    $_" }
    }
} finally {
    if (Test-Path -LiteralPath $project) {
        Set-Location -LiteralPath $project
        $ErrorActionPreference = "Continue"
        foreach ($name in $boxes) {
            & $Terra $name rm --force --purge --timeout 5 *> $null
        }
    }
    Pop-Location
    if (-not [Console]::IsOutputRedirected) { Write-Summary }
    $env:HOME = $savedHome
    $env:USERPROFILE = $savedProfile
    if ($passed) {
        Remove-Item -Recurse -Force -LiteralPath $work
    } else {
        Write-Host "kept $work for inspection"
    }
}
# Explicit: the cleanup's last native call would otherwise set the script's exit code.
if ($passed) { exit 0 } else { exit 1 }
