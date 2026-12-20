$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $Root

Write-Host "==> Building Windows x64 release (halo.exe)..."
cargo build --release --bin halo
if ($LASTEXITCODE -ne 0) { throw "cargo build --release --bin halo failed" }

$proc = Start-Process -FilePath "$Root\target\release\halo.exe" -ArgumentList "--self-test" -NoNewWindow -Wait -PassThru
if ($proc.ExitCode -ne 0) { throw "halo.exe --self-test failed with exit code $($proc.ExitCode)" }

cargo test --release
if ($LASTEXITCODE -ne 0) { throw "cargo test --release failed" }

$DistDir = Join-Path $Root "dist"
$StageDir = Join-Path $DistDir "stage-windows-x64"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "extensions") | Out-Null

Copy-Item "$Root\target\release\halo.exe" (Join-Path $StageDir "halo.exe")
Copy-Item -Recurse "$Root\extensions\halo-editor-bridge" (Join-Path $StageDir "extensions\halo-editor-bridge")
Copy-Item "$Root\scripts\install-vscode-bridge.ps1" (Join-Path $StageDir "install-vscode-bridge.ps1")
Copy-Item "$Root\README.md" (Join-Path $StageDir "README.md")

$OutZip = Join-Path $DistDir "Halo-windows-x64.zip"
$OutSha = "$OutZip.sha256"
if (Test-Path $OutZip) { Remove-Item -Force $OutZip }
if (Test-Path $OutSha) { Remove-Item -Force $OutSha }

Compress-Archive -Path "$StageDir\*" -DestinationPath $OutZip -CompressionLevel Optimal
$Hash = (Get-FileHash -Algorithm SHA256 $OutZip).Hash.ToLower()
"$Hash  Halo-windows-x64.zip" | Set-Content -Encoding ASCII $OutSha
Remove-Item -Recurse -Force $StageDir

Write-Host "==> Packaged: $OutZip"
Get-Content $OutSha
