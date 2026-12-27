# ---------------------------------------------------------------------------
# Stardust Net one-line installer for Windows (PowerShell 5+ / 7+)
#
#   irm https://sdn.51pwn.com/install.ps1 | iex
#   # or:  powershell -ExecutionPolicy Bypass -File install.ps1
#   # optional: $env:STARDUST_VERSION = "v0.1.0"; iex (irm https://sdn.51pwn.com/install.ps1)
#
# Downloads the release from GitHub Releases, verifies the core binary against
# the release's checksums.json (SHA-256), installs into
# %LOCALAPPDATA%\StardustNet and adds it to the user PATH. Submodules are NOT
# loaded by default; they are fetched on demand (verified against GitHub
# Release checksums) when you click "Load" in the console.
# ---------------------------------------------------------------------------
$ErrorActionPreference = 'Stop'
$Repo = 'hktalent/stardust-net'
$Platform = 'x86_64-pc-windows-msvc'
if ($env:PROCESSOR_ARCHITECTURE -eq 'ARM64') {
  Write-Host '目前 Windows 仅提供 x86_64 版本（ARM64 设备可通过模拟运行或在 WSL 中使用 install.sh）。' -ForegroundColor Yellow
}

$Tag = $env:STARDUST_VERSION
if (-not $Tag) {
  $rel = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" -Headers @{ 'User-Agent' = 'stardust-install' }
  $Tag = $rel.tag_name
}
if (-not $Tag.StartsWith('v')) { $Tag = "v$Tag" }
$Base = "https://github.com/$Repo/releases/download/$Tag"
$Tmp = Join-Path $env:TEMP ("stardust-install-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $Tmp -Force | Out-Null

Write-Host "==> Stardust Net $Tag · $Platform"
$manifestPath = Join-Path $Tmp 'checksums.json'
Invoke-WebRequest -Uri "$Base/checksums.json" -OutFile $manifestPath -UseBasicParsing
$manifest = Get-Content -Raw -Encoding UTF8 $manifestPath | ConvertFrom-Json
$entry = $manifest.files | Where-Object { $_.kind -eq 'core' -and $_.platform -eq $Platform } | Select-Object -First 1
if (-not $entry) { throw "checksums.json 中没有当前平台 $Platform 的主程序条目" }

$archive = "stardust-net-cli-$Platform.zip"
$zipPath = Join-Path $Tmp $archive
Write-Host "==> 下载 $archive"
Invoke-WebRequest -Uri "$Base/$archive" -OutFile $zipPath -UseBasicParsing

Expand-Archive -Path $zipPath -DestinationPath (Join-Path $Tmp 'x') -Force
$core = Get-ChildItem -Path (Join-Path $Tmp 'x') -Recurse -Filter 'stardust.exe' | Select-Object -First 1
if (-not $core) { throw '归档中未找到 stardust.exe' }
$hash = (Get-FileHash -Path $core.FullName -Algorithm SHA256).Hash.ToLower()
if ($entry.size -and $core.Length -ne [int64]$entry.size) { throw "校验失败：主程序大小不符（期望 $($entry.size)，实际 $($core.Length)）" }
if ($hash -ne $entry.sha256.ToLower()) { throw '校验失败：主程序 SHA-256 不符' }
Write-Host ("==> 校验通过（SHA-256 {0}…）" -f $entry.sha256.Substring(0, 16))

$dest = Join-Path $env:LOCALAPPDATA 'StardustNet'
New-Item -ItemType Directory -Path $dest -Force | Out-Null
Copy-Item -Path (Join-Path $core.DirectoryName '*') -Destination $dest -Recurse -Force
# Make sure `stardust` resolves in cmd / PowerShell (stardust.exe is on PATH directly).
$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not $userPath) { $userPath = '' }
$parts = $userPath.Split(';') | Where-Object { $_ }
if ($parts -notcontains $dest) {
  $newPath = (($parts + $dest) -join ';')
  [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
  Write-Host "==> 已将 $dest 加入当前用户 PATH（新开终端后生效）"
}
$env:Path = "$dest;$env:Path"
try { & (Join-Path $dest 'stardust.exe') --version } catch { }
Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
Write-Host ''
Write-Host '==> 下一步（新开一个终端）：' -ForegroundColor Green
Write-Host '    stardust init --agree-covenant     # 首次使用：同意公约并生成随机节点身份（无需注册）'
Write-Host '    stardust web                       # 打开本地控制台（默认 http://127.0.0.1:9787）'
Write-Host '  子模块默认不加载：在控制台点击「加载」时才按需从 GitHub 校验清单 / sdn / P2P 获取并验真。'
