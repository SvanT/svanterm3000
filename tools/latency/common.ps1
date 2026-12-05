# Shared by the measuring tools: the server, the test scripts on it, and test
# windows. Test windows always run a script (--exec) under a unique title,
# never a login shell (that would attach to the real tmux session), and are
# stopped by their own process only. Server-side, only the throwaway tmux
# servers svbench-* are ever started or killed.
$ErrorActionPreference = 'Stop'
$Root = Split-Path (Split-Path $PSScriptRoot)

# The ssh host from the repo root's config.json, the one build.ps1 installs.
function Get-SshHost {
    $config = Join-Path $Root 'config.json'
    if (-not (Test-Path -LiteralPath $config)) { throw 'No config.json at the repo root.' }
    (Get-Content -LiteralPath $config -Raw | ConvertFrom-Json).sshHost
}

# Copy remote\*.sh to /tmp/svanterm-bench on the server.
function Send-RemoteScripts {
    $sshHost = Get-SshHost
    ssh -o BatchMode=yes $sshHost 'mkdir -p /tmp/svanterm-bench'
    scp -q -o BatchMode=yes (Get-ChildItem (Join-Path $PSScriptRoot 'remote') -Filter *.sh).FullName "${sshHost}:/tmp/svanterm-bench/"
    if ($LASTEXITCODE -ne 0) { throw 'Copying the test scripts to the server failed.' }
}

# Kill the throwaway tmux servers (never the user's own tmux).
function Stop-RemoteTmux {
    # Then wait until their processes are gone (up to 15 s): a server that
    # still flooded took seconds to exit after it stopped answering, and a
    # new one on its socket meanwhile ended with "server exited
    # unexpectedly" (the window reconnected for ~9 s).
    ssh -o BatchMode=yes (Get-SshHost) 'for s in svbench-lat svbench-flood svbench-silent; do tmux -L $s kill-server 2>/dev/null; i=0; while pgrep -u "$(id -u)" -f "^tmux .*-L $s " >/dev/null && [ $i -lt 150 ]; do sleep 0.1; i=$((i+1)); done; done; true'
}

# Start an exe running a remote script under a unique title; returns the
# process. -Control: as a tmux control-mode client (the scenario scripts that
# take tmux flags: lat, flood, flood-beside).
function Start-TestWindow([string]$Exe, [string]$Script, [string]$Title, [switch]$Control) {
    $exe = (Resolve-Path -LiteralPath $Exe).Path
    $cmd = if ($Control) { "--exec `"sh /tmp/svanterm-bench/$Script -C`" --control" } else { "--exec `"sh /tmp/svanterm-bench/$Script`"" }
    Start-Process -FilePath $exe -ArgumentList "$cmd --title $Title" -WorkingDirectory (Split-Path $exe) -PassThru
}

function Stop-TestWindow($Process) {
    if (-not $Process -or $Process.HasExited) { return }
    [void]$Process.CloseMainWindow()
    if (-not $Process.WaitForExit(3000)) { Stop-Process -Id $Process.Id -Force -ErrorAction SilentlyContinue }
}

# Scenario name -> remote script.
$Scenarios = @{ idle = 'lat.sh'; flood = 'flood.sh'; 'flood-beside' = 'flood-beside.sh'; dense = 'dense.sh'; silent = 'silent.sh' }
