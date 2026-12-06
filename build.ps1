$ErrorActionPreference = 'Stop'
# Builds svanterm, checks the new executable, then installs it at a stable
# path outside cargo's target directory (bin\release): the svanterm you use
# day to day runs from there, while experiments run from target\ and never
# touch it. Same pattern as smp's build.ps1.
$root = $PSScriptRoot
$binRoot = [IO.Path]::GetFullPath((Join-Path $root 'bin'))
$installed = Join-Path $binRoot 'release'
$stage = Join-Path $binRoot ('stage-' + [Guid]::NewGuid().ToString('N'))
$backup = Join-Path $binRoot ('previous-build-' + [Guid]::NewGuid().ToString('N'))

function Assert-TerminalStopped {
    $running = Get-Process svanterm3000 -ErrorAction SilentlyContinue | Where-Object {
        $_.Path -and $_.Path.StartsWith($installed + '\', [StringComparison]::OrdinalIgnoreCase)
    }
    if ($running) { throw 'Close svanterm3000 (bin\release) before running build.cmd. No running copy will be stopped.' }
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw 'Rust is not installed: run "winget install Rustlang.Rustup", then open a new terminal.'
}
# config.json at the repo root, copied next to the installed exe.
$config = Join-Path $root 'config.json'
if (-not (Test-Path -LiteralPath $config)) { throw 'No config.json at the repo root (it needs at least {"sshHost": "user@host"}).' }

Assert-TerminalStopped
& (Join-Path $root 'scripts\fetch-ghostty-vt.ps1')
Push-Location $root
# --locked: exactly the versions in Cargo.lock; fails instead of updating it
# (like npm ci). Update on purpose with `cargo update`.
try { & cargo build --release --locked } finally { Pop-Location }
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$built = Join-Path $root 'target\release'
[IO.Directory]::CreateDirectory($stage) | Out-Null
Copy-Item -LiteralPath (Join-Path $built 'svanterm3000.exe'), (Join-Path $built 'svanterm3000.pdb'), (Join-Path $built 'ghostty-vt.dll') -Destination $stage
Copy-Item -LiteralPath $config -Destination (Join-Path $stage 'config.json')
# Exercises the real dependencies (config, libghostty-vt, DirectWrite fonts)
# before the installed svanterm is replaced. No window, no connection.
$check = Start-Process -FilePath (Join-Path $stage 'svanterm3000.exe') -ArgumentList '--startup-check' -WindowStyle Hidden -PassThru
if (-not $check.WaitForExit(30000)) {
    $check.Kill()
    throw 'Startup check timed out. Existing svanterm was not replaced.'
}
if ($check.ExitCode -ne 0) { throw "Startup check failed ($($check.ExitCode)). Existing svanterm was not replaced." }

Assert-TerminalStopped
foreach ($target in @($installed, $stage, $backup)) {
    if (-not [IO.Path]::GetFullPath($target).StartsWith($binRoot + '\', [StringComparison]::OrdinalIgnoreCase)) {
        throw "Build path escaped the output directory: $target"
    }
}
if (Test-Path -LiteralPath $installed) { Move-Item -LiteralPath $installed -Destination $backup }
try { Move-Item -LiteralPath $stage -Destination $installed }
catch {
    if ((Test-Path -LiteralPath $backup) -and -not (Test-Path -LiteralPath $installed)) {
        Move-Item -LiteralPath $backup -Destination $installed
    }
    throw
}
Write-Host "Built and startup-checked: $(Join-Path $installed 'svanterm3000.exe')"
if (Test-Path -LiteralPath $backup) { Write-Host "Previous output retained at: $backup" }

# Keep the two newest retained builds; remove older ones and any staging
# folder a failed build left behind.
$keepPrevious = 2
$retained = @(Get-ChildItem -LiteralPath $binRoot -Directory -Filter 'previous-build-*' | Sort-Object CreationTime -Descending)
$stale = @($retained | Select-Object -Skip $keepPrevious) + @(Get-ChildItem -LiteralPath $binRoot -Directory -Filter 'stage-*')
foreach ($old in $stale) {
    if ($old.FullName.StartsWith($binRoot + '\', [StringComparison]::OrdinalIgnoreCase)) {
        Remove-Item -LiteralPath $old.FullName -Recurse -Force
        Write-Host "Removed old build output: $($old.Name)"
    }
}
