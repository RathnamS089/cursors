param(
  [ValidateSet("x64", "x86")]
  [string]$Arch = "x64"
)

$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
Set-Location $Root

$Target = if ($Arch -eq "x86") { "i686-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
$ExePath = Join-Path $Root "target\$Target\release\halo.exe"

Write-Host "==> Building Windows $Arch release ($Target -> halo.exe)..."
cargo build --release --target $Target --bin halo
if ($LASTEXITCODE -ne 0) { throw "cargo build --release --target $Target --bin halo failed" }

$proc = Start-Process -FilePath $ExePath -ArgumentList "--self-test" -NoNewWindow -Wait -PassThru
if ($proc.ExitCode -ne 0) { throw "halo.exe ($Arch) --self-test failed with exit code $($proc.ExitCode)" }

cargo test --release --target $Target
if ($LASTEXITCODE -ne 0) { throw "cargo test --release --target $Target failed" }

$DistDir = Join-Path $Root "dist"
$StageDir = Join-Path $DistDir "stage-windows-$Arch"
if (Test-Path $StageDir) { Remove-Item -Recurse -Force $StageDir }
New-Item -ItemType Directory -Force -Path (Join-Path $StageDir "extensions") | Out-Null

Copy-Item $ExePath (Join-Path $StageDir "halo.exe")
Copy-Item -Recurse "$Root\extensions\halo-editor-bridge" (Join-Path $StageDir "extensions\halo-editor-bridge")
Copy-Item "$Root\scripts\install-vscode-bridge.ps1" (Join-Path $StageDir "install-vscode-bridge.ps1")
Copy-Item "$Root\README.md" (Join-Path $StageDir "README.md")

$ZipName = "Halo-windows-$Arch.zip"
$OutZip = Join-Path $DistDir $ZipName
$OutSha = "$OutZip.sha256"
if (Test-Path $OutZip) { Remove-Item -Force $OutZip }
if (Test-Path $OutSha) { Remove-Item -Force $OutSha }

Compress-Archive -Path "$StageDir\*" -DestinationPath $OutZip -CompressionLevel Optimal
$Hash = (Get-FileHash -Algorithm SHA256 $OutZip).Hash.ToLower()
"$Hash  $ZipName" | Set-Content -Encoding ASCII $OutSha
Remove-Item -Recurse -Force $StageDir

Write-Host "==> Packaged: $OutZip"
Get-Content $OutSha
