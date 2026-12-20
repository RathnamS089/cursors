$ErrorActionPreference = "Stop"
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$Src = Join-Path $ScriptDir "extensions\halo-editor-bridge"
if (-not (Test-Path $Src)) {
  $Src = Join-Path (Split-Path -Parent $ScriptDir) "extensions\halo-editor-bridge"
}

foreach ($Base in @("$env:USERPROFILE\.vscode\extensions", "$env:USERPROFILE\.vscode-insiders\extensions")) {
  $Dest = Join-Path $Base "halo.halo-editor-bridge-0.1.0"
  New-Item -ItemType Directory -Force -Path $Dest | Out-Null
  Copy-Item -Recurse -Force "$Src\*" $Dest
  Write-Host "Installed Halo Live Editor Bridge -> $Dest"
}
Write-Host "Run 'Developer: Reload Window' in VS Code / VS Code Insiders to activate."
