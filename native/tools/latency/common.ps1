# Shared by the measuring tools: the server, the test scripts on it, and test
# windows. Test windows always run a script (--exec) under a unique title,
# never a login shell (that would attach to the real tmux session), and are
# stopped by their own process only. Server-side, only the throwaway tmux
# servers svbench-* are ever started or killed.
$ErrorActionPreference = 'Stop'
$Native = Split-Path (Split-Path $PSScriptRoot)

# The ssh host from config.json (the repo root's, or native\'s), as build.ps1 finds it.
function Get-SshHost {
    $config = @((Join-Path $Native '..\config.json'), (Join-Path $Native 'config.json')) | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    if (-not $config) { throw 'No config.json at the repo root or in native\.' }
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
    ssh -o BatchMode=yes (Get-SshHost) 'tmux -L svbench-lat kill-server 2>/dev/null; tmux -L svbench-flood kill-server 2>/dev/null; true'
}

# Start an exe running a remote script under a unique title; returns the process.
function Start-TestWindow([string]$Exe, [string]$Script, [string]$Title) {
    $exe = (Resolve-Path -LiteralPath $Exe).Path
    Start-Process -FilePath $exe -ArgumentList "--exec `"sh /tmp/svanterm-bench/$Script`" --title $Title" -WorkingDirectory (Split-Path $exe) -PassThru
}

function Stop-TestWindow($Process) {
    if (-not $Process -or $Process.HasExited) { return }
    [void]$Process.CloseMainWindow()
    if (-not $Process.WaitForExit(3000)) { Stop-Process -Id $Process.Id -Force -ErrorAction SilentlyContinue }
}

# Scenario name -> remote script.
$Scenarios = @{ idle = 'lat.sh'; flood = 'flood.sh'; 'flood-beside' = 'flood-beside.sh'; dense = 'dense.sh' }
