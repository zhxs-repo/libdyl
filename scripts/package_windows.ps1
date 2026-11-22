param(
    [string]$ExePath,
    [string]$FfmpegBin,
    [string]$Dist
)
$ErrorActionPreference = 'Stop'

function Get-Sonames([string]$Path) {
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    $text = [System.Text.Encoding]::ASCII.GetString($bytes)
    [regex]::Matches($text, '(?i)(av|sw)[a-z]+-[0-9]+\.dll|dav1d\.dll') |
        ForEach-Object { $_.Value.ToLower() } |
        Sort-Object -Unique
}

$queue = @(Get-Sonames $ExePath)
if ($queue.Count -eq 0) {
    Write-Error "没从 $ExePath 读到任何 av*/sw* 导入，二进制不像 MSVC 产物？"
    exit 1
}

$needed = @()
$seen = @{}
while ($queue.Count -gt 0) {
    $name = $queue[0]
    if ($queue.Count -gt 1) {
        $queue = @($queue[1..($queue.Count - 1)])
    } else {
        $queue = @()
    }
    if ($seen.ContainsKey($name)) { continue }
    $seen[$name] = $true
    $src = Join-Path $FfmpegBin $name
    if (-not (Test-Path -LiteralPath $src)) {
        Write-Error "依赖 $name 在 $FfmpegBin 里找不到（构建用的 FFmpeg 和这套不一致？）"
        exit 1
    }
    $needed += $name
    $queue += @(Get-Sonames $src)
}

if (Test-Path $Dist) { Remove-Item -Recurse -Force $Dist }
New-Item -ItemType Directory -Path $Dist -Force | Out-Null

Copy-Item -LiteralPath $ExePath -Destination $Dist
Write-Host "==> 已复制: dyl-player.exe"

foreach ($name in $needed) {
    Copy-Item -LiteralPath (Join-Path $FfmpegBin $name) -Destination $Dist
}
Write-Host "==> 已复制: $($needed -join ' ')"

$vcruntime = $null
$redistGlobs = @(
    'C:\Program Files (x86)\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll',
    'C:\Program Files\Microsoft Visual Studio\*\*\VC\Redist\MSVC\*\x64\Microsoft.VC*.CRT\vcruntime140.dll'
)
foreach ($glob in $redistGlobs) {
    $hits = @(Resolve-Path $glob -ErrorAction SilentlyContinue | Sort-Object Path | Select-Object -Last 1)
    if ($hits.Count -gt 0) { $vcruntime = $hits[0].Path; break }
}
if (-not $vcruntime) {
    $sysVc = Join-Path $env:SystemRoot 'System32\vcruntime140.dll'
    if (Test-Path -LiteralPath $sysVc) { $vcruntime = $sysVc }
}

if ($vcruntime) {
    Copy-Item -LiteralPath $vcruntime -Destination (Join-Path $Dist 'vcruntime140.dll')
    Write-Host "==> 已复制: vcruntime140.dll  (来源 $vcruntime)"
} else {
    Write-Warning "本机找不到 vcruntime140.dll；FFmpeg DLL 依赖它。"
    Write-Warning "要么装上 VC++ 2015-2022 (x64) 运行库再重跑，要么告知用户自行安装。"
}