# R-Paste 构建脚本（Windows）
#
# 用途：自动定位并加载本机 MSVC 工具链环境，再调用 cargo 编译。
# 不依赖当前终端是否已运行过 vcvars64.bat —— 否则 mimalloc / rusqlite(bundled)
# 这类需要 C/C++ 编译器 crate 会报 "fatal error C1034: stdarg.h: 找不到路径"。
#
# 用法：
#   .\build.ps1              编译 release，产物 target\release\rpaste.exe
#   .\build.ps1 -DebugBuild  编译 debug
#   .\build.ps1 run          编译 release 后直接启动
#   .\build.ps1 -ExtraArgs "--locked"

[CmdletBinding()]
param(
    # 不用 -Debug：那是 PowerShell 的通用参数名，会冲突
    [switch]$DebugBuild,
    [string]$Action = "build",
    [string[]]$ExtraArgs = @()
)

$ErrorActionPreference = "Stop"

function Fail($msg) {
    Write-Host "错误: $msg" -ForegroundColor Red
    exit 1
}

# ---- 1. 定位 Visual Studio 安装 ----
# 优先 2022 BuildTools：实测这套工具集 cc-rs 调用正常。VS18（VS 2026）的 cl.exe
# 被 cc-rs 用全路径直接调用时会 exit code 2 且 stderr 全空（DLL 搜索路径没带上），
# 只有手动把 bin 塞进 PATH 才编得动，作为备选。
$vsPath = $null
foreach ($p in @(
    "C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools",
    "C:\Program Files\Microsoft Visual Studio\2022\BuildTools",
    "C:\Program Files\Microsoft Visual Studio\2022\Community"
)) { if (Test-Path "$p\VC\Tools\MSVC") { $vsPath = $p; break } }

if (-not $vsPath) {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (Test-Path $vswhere) {
        $vsPath = & $vswhere -latest -products * `
            -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
            -property installationPath 2>$null | Select-Object -First 1
    }
}
if (-not $vsPath) { Fail "未找到带 VC 工具的 Visual Studio / Build Tools，请先安装「使用 C++ 的桌面开发」工作负载。" }

# ---- 2. 取最新的 MSVC 工具集与 Windows SDK ----
$msvcRoot = Join-Path $vsPath "VC\Tools\MSVC"
$msvcVer = Get-ChildItem $msvcRoot -Directory -ErrorAction Stop |
    Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
if (-not $msvcVer) { Fail "在 $msvcRoot 下没有找到 MSVC 工具集。" }
$msvc = $msvcVer.FullName

$sdkRoot = "${env:ProgramFiles(x86)}\Windows Kits\10"
$sdkVer = Get-ChildItem (Join-Path $sdkRoot "Include") -Directory -ErrorAction SilentlyContinue |
    Where-Object { $_.Name -match '^\d+\.\d+' } |
    Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
if (-not $sdkVer) { Fail "未找到 Windows 10/11 SDK（$sdkRoot\Include）。" }
$v = $sdkVer.Name

# ---- 3. 注入编译环境 ----
$env:INCLUDE = @(
    "$msvc\include",
    "$sdkRoot\Include\$v\ucrt",
    "$sdkRoot\Include\$v\shared",
    "$sdkRoot\Include\$v\um",
    "$sdkRoot\Include\$v\winrt"
) -join ';'

$env:LIB = @(
    "$msvc\lib\x64",
    "$sdkRoot\Lib\$v\ucrt\x64",
    "$sdkRoot\Lib\$v\um\x64"
) -join ';'

$env:PATH = "$msvc\bin\Hostx64\x64;" + $env:PATH
$env:VCINSTALLDIR    = Join-Path $vsPath "VC\"
$env:WindowsSdkDir   = "$sdkRoot\"
$env:VCToolsInstallDir = "$msvc\"

# 显式指定编译器，让头文件和编译器来自同一套工具集。
# 不指定时 cc-rs 会自己探测工具链，在某些机器上会出现「头文件来自 A 版、
# 编译器是 B 版」的混装。虽然实测混装也能编过，但显式指定更可预测。
$clPath = "$msvc\bin\Hostx64\x64\cl.exe"
$env:CC  = $clPath
$env:CXX = $clPath
$env:CRATE_CC_NO_DEFAULTS = "1"

# 编译器要把中间文件写进 %TEMP%。某些受限环境（沙箱、重定向的用户配置）下
# 那一步会被拒绝访问，cl 会静默卡死在探针阶段（CPU 0%，编译永不结束）。
$tmp = Join-Path $PSScriptRoot ".tmp"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
$env:TEMP = $tmp
$env:TMP  = $tmp

Write-Host "MSVC  $($msvcVer.Name)" -ForegroundColor DarkGray
Write-Host "SDK   $v" -ForegroundColor DarkGray

# ---- 4. 编译 ----
$cargoArgs = @()
if (-not $DebugBuild) { $cargoArgs += "--release" }
if ($ExtraArgs -and $ExtraArgs.Count -gt 0) { $cargoArgs += $ExtraArgs }
$profileDir = if ($DebugBuild) { "debug" } else { "release" }

Push-Location $PSScriptRoot
try {
    & cargo build @cargoArgs
    if ($LASTEXITCODE -ne 0) { Fail "cargo build 失败（退出码 $LASTEXITCODE）。" }

    $exe = Join-Path $PSScriptRoot "target\$profileDir\rpaste.exe"
    if (-not (Test-Path $exe)) { Fail "编译完成但未找到 $exe。" }

    # ---- 5. 修正完整性级别 ----
    # 项目所在目录的上级若带 Low Mandatory Level（沙箱写入、从网络解压的常见
    # 副作用），新建的 exe 会继承这个标记。低完整性进程**写不了 %LOCALAPPDATA%**，
    # 于是日志打不开、数据库打不开、托盘注册不上——表现就是「双击后托盘没图标、
    # 粘贴全废」，而代码和编译链完全正常。
    # 目录设成继承 Medium 管住以后新建的文件，再对产物本身兜一次。
    & icacls $PSScriptRoot /setintegritylevel "(OI)(CI)Medium" 2>&1 | Out-Null
    & icacls $exe /setintegritylevel Medium 2>&1 | Out-Null
    $lvl = (& icacls $exe 2>&1 | Select-String "Mandatory") -join ""
    if ($lvl -match "Low Mandatory") {
        Write-Host "警告: 产物仍是低完整性级别，运行时将无法写入用户数据目录。" -ForegroundColor Yellow
        Write-Host "      手动执行: icacls `"$exe`" /setintegritylevel Medium" -ForegroundColor Yellow
    }

    Write-Host "OK -> $exe" -ForegroundColor Green

    if ($Action -eq "run") {
        # 先结束已在跑的实例，避免单实例锁导致新进程直接退出
        Get-Process rpaste -ErrorAction SilentlyContinue | Stop-Process -Force
        Start-Sleep -Milliseconds 300
        Start-Process $exe
        Write-Host "已启动。" -ForegroundColor Green
    }
}
finally {
    Pop-Location
}
