; Meowody 安装包（Inno Setup 7）。
;
; # 设计约束（都来自需求，不是随手写的）
;
; 1. **不装任何服务、不写注册表 Run 键、不开机自启**。§AC-NF7.1 要求代码树里
;    没有自动更新/遥测/远程配置；安装器同样不能偷偷加一个自启项把「不联网」的
;    承诺从另一条路破坏掉。要开机启动由用户自己在「启动」文件夹里放快捷方式。
; 2. **不留外部 dll**。AC-NF1.4 的「单文件」是指程序本体，但安装器也不能塞
;    VC++ 运行库之类的额外依赖——Rust 静态链接，本来就不需要。
; 3. **卸载不清用户数据**，除非用户勾选。`%LOCALAPPDATA%\Meowody\` 里有
;    config.toml 与日志；日志是排查问题的唯一线索，不能因为重装就没了。
; 4. **不写 HKLM**（除卸载信息），普通用户权限即可安装。
;
; 编译：
;   ISCC.exe installer\meowody.iss   （用已安装的 Inno Setup 7 的 ISCC，或用其完整路径）

#define AppName        "Meowody"
#define AppVersion     "2.6.2"
#define AppPublisher   "YunQian"
#define AppURL         "https://github.com/YunQian92111/Meowody"
#define AppExeName     "meowody.exe"

; 源二进制由 ISCC 的 /D 参数或下面的默认相对路径决定。
; 用相对路径（相对本 .iss 所在目录），这样从仓库任意位置调用都能找到。
#ifndef SourceExe
  #define SourceExe "..\target\release\meowody.exe"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
AppId={{8F3A2C41-6D19-4E77-9B0C-2E5F1A9D3B84}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}
AppUpdatesURL={#AppURL}
VersionInfoVersion={#AppVersion}
; 纯 64 位（wgpu/DX12 与 SMTC 都按 x64 构建）
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; 默认装到用户目录：不需要管理员权限，也不会被 UAC 拦。
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
; 只允许普通用户权限安装
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
OutputDir={#OutputDir}
OutputBaseFilename=Meowody-{#AppVersion}-setup
SetupIconFile=..\assets\meowody.ico
UninstallDisplayIcon={app}\{#AppExeName}
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; 允许用户自选安装目录：把「选择安装位置」页打开（`auto` 会因为默认目录是
; {autopf} 而自动隐藏该页，用户改不了路径，不符合需求）。
DisableDirPage=no
DisableReadyMemo=no
; 仅面向 Windows 11（64 位）；未对 Windows 10 进行针对性适配。
MinVersion=10.0.22000
LicenseFile=..\LICENSE
; 批次 6：已运行实例的关闭由 [Code] 的 `--exit` 协议负责（优雅收尾 + 等单实例互斥体释放），
; 不走 Inno / Restart Manager 自带的 CloseApplications：旧版（≤1.5.1）把 WM_CLOSE 拦成
; 「隐藏到托盘」，Restart Manager 的温和关闭不会让进程退出；而它的强制终止路径又会绕过
; 保存配置 / 停 worker / 注销热键等收尾。这里显式关掉，避免两套关闭机制互相干扰。
CloseApplications=no
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
chinesesimplified.CreateDesktopIcon=创建桌面快捷方式
chinesesimplified.LaunchApp=立即启动 {#AppName}
chinesesimplified.AdditionalTasks=附加任务
chinesesimplified.UninstallUserDataPrompt=是否同时删除配置文件和日志？
chinesesimplified.UninstallUserDataLocation=位置：%1
chinesesimplified.UninstallUserDataDetail=里面包含 config.toml（你的设置）与 logs（排查问题时用）。
chinesesimplified.UninstallUserDataKeepNote=选择「否」会保留它们，重新安装后设置还在。
chinesesimplified.AppRunningInstallPrompt=Meowody 正在运行，安装程序需要在开始安装前关闭它。继续吗？
chinesesimplified.InstallCloseFailed=无法关闭正在运行的 Meowody，安装已取消。请从任务栏托盘菜单退出 Meowody 后重试安装。
chinesesimplified.UninstallCloseFailed=无法关闭正在运行的 Meowody，卸载已取消。请从任务栏托盘菜单退出 Meowody 后重试。
english.CreateDesktopIcon=Create a desktop shortcut
english.LaunchApp=Launch {#AppName} now
english.AdditionalTasks=Additional tasks
english.UninstallUserDataPrompt=Also delete your settings and logs?
english.UninstallUserDataLocation=Location: %1
english.UninstallUserDataDetail=Contains config.toml (your settings) and logs (useful for troubleshooting).
english.UninstallUserDataKeepNote=Choose No to keep them; your settings will still be there after reinstalling.
english.AppRunningInstallPrompt=Meowody is running. Setup needs to close it before installing. Continue?
english.InstallCloseFailed=Unable to close the running Meowody instance. Installation was cancelled. Please exit Meowody from the taskbar tray menu and try again.
english.UninstallCloseFailed=Unable to close the running Meowody instance. Uninstallation was cancelled. Please exit Meowody from the taskbar tray menu and try again.

[Tasks]
; **没有**「开机自启」这一项，是有意的（见文件头约束 1）。
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalTasks}"; Flags: unchecked

[Files]
; DestName 必须固定为 meowody.exe：发布时 SourceExe 常指向带版本号的冻结样本
; （如 meowody-2.4.4.exe），若不写 DestName，安装出来的就是带版本号的文件名，
; 旧的 meowody.exe 不会被替换，用户启动的仍是旧版本。
Source: "{#SourceExe}"; DestDir: "{app}"; DestName: "{#AppExeName}"; Flags: ignoreversion
; 许可证、版权说明与第三方声明一起带上，用户能在安装目录里看到。
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\COPYRIGHT"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\README.md"; DestDir: "{app}"; DestName: "README.md"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\THIRD-PARTY-NOTICES.md"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\LICENSES\*"; DestDir: "{app}\LICENSES"; Flags: ignoreversion skipifsourcedoesntexist
; 由 tools\build.ps1 调用 tools\collect-licenses.ps1 自动生成；
; 若缺失，ISCC 会直接报错，避免打出漏掉依赖许可证的安装包。
Source: "..\target\third-party-licenses\*"; DestDir: "{app}\THIRD-PARTY-LICENSES"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExeName}"; Description: "{cm:LaunchApp}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
; M-12：**不要**递归删除 {app}。
;
; Inno 本来就会卸载自己装进 {app} 的每一个文件；`filesandordirs {app}` 会把
; 用户自选安装目录（`DisableDirPage=no` 允许选 `D:\` 这类共享目录）里的
; **其它内容一并清空**。程序运行期生成的数据全部写在
; `%LOCALAPPDATA%\Meowody`（配置 / 日志 / 无歌词缓存），不经 {app}，
; 由下面 Code 段的确认框决定去留 —— 这里没有任何需要额外清理的路径。

[Code]
// 卸载时问一次要不要连用户数据一起删。
// 默认「否」（保留）——配置文件里可能有用户手写的 DeviceID 偏好，
// 日志是排查问题的唯一线索，误删了找不回来。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  UserDir: String;
  Msg: String;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    UserDir := ExpandConstant('{localappdata}\Meowody');
    // 静默卸载（/VERYSILENT）绝不能弹框 —— 会卡住自动化脚本，
    // 而静默卸载的语义本来就是「别问我」。此时**保留**用户数据：
    // 静默卸载者要么是在升级/重装（数据要留着），要么是在做批量清理
    // （那种场景会自己删 %LOCALAPPDATA%，用不着我们帮忙）。
    if UninstallSilent then
    begin
      Log('静默卸载：保留用户数据 ' + UserDir);
      exit;
    end;
    if DirExists(UserDir) then
    begin
      Msg := CustomMessage('UninstallUserDataPrompt') + #13#10 + #13#10 +
             FmtMessage(CustomMessage('UninstallUserDataLocation'), [UserDir]) + #13#10 +
             CustomMessage('UninstallUserDataDetail') + #13#10#13#10 +
             CustomMessage('UninstallUserDataKeepNote');
      if MsgBox(Msg,
                mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      begin
        DelTree(UserDir, True, True, True);
      end;
    end;
  end;
end;

// ============================================================================
// 批次 6：安装 / 更新 / 卸载前优雅退出正在运行的 Meowody
// ============================================================================
// 为什么不用 Inno 自带的 CloseApplications（Restart Manager）：
//   - 旧版（≤1.5.1）的窗口 wndproc 把 WM_CLOSE 拦成「隐藏到托盘」，Restart Manager 的
//     温和关闭请求不会让进程退出；它随后的强制终止则绕过配置写盘 / worker join 等收尾。
//   - 新版的 `--exit` 协议（crates/meowody-win/src/exit_request.rs）：辅助进程只发一条
//     注册窗口消息（`Meowody.ExitRequest.v1`）给 `Meowody.BroadcastSink` 窗口，旧实例
//     走与托盘「退出」相同的收尾流程后释放单实例互斥体 `Local\Meowody.SingleInstance`；
//     安装器只要等这个互斥体消失即可确认旧进程真的退出了（比 tasklist 轮询轻、也更准）。
//   - 超时 / 旧版不认 `--exit` / 进程卡死时，才回退到 `taskkill /F`（最后手段，不是首选）。
//   - 旧版 1.5.1 也持有同名互斥体（已在本机用实际运行的旧版进程验证），因此「检测」和
//     「等待退出」对所有版本都成立；旧版没有 BroadcastSink 窗口，`--exit` 会在超时后返回
//     非 0，安装器再等 2 秒兜底后走 taskkill 回退。
const
  InstanceMutex = 'Local\Meowody.SingleInstance';

function MeowodyRunning(): Boolean;
begin
  // 只按单实例互斥体判断：`--exit` 辅助进程本身不创建该互斥体，不会被误判成「在运行」。
  Result := CheckForMutexes(InstanceMutex);
end;

// 轮询等单实例互斥体消失（= 旧进程的 Session 已析构：写盘、热键、worker、窗口都收尾了）。
// 返回 True 表示已确认退出。
function WaitForMeowodyExit(TimeoutMs: Integer): Boolean;
var
  Waited: Integer;
begin
  Waited := 0;
  while CheckForMutexes(InstanceMutex) and (Waited < TimeoutMs) do
  begin
    Sleep(100);
    Waited := Waited + 100;
  end;
  Result := not CheckForMutexes(InstanceMutex);
end;

// 优雅关闭正在运行的实例；返回 True 表示已确认它退出（或本来就没在运行）。
//
// 必须在 {app} 已确定的阶段调用（PrepareToInstall / InitializeUninstall）；不能在
// InitializeSetup 里调用 —— 那里用户还没选安装目录，{app} 常量不可用。
function StopRunningMeowody(): Boolean;
var
  ExePath: String;
  ResultCode: Integer;
begin
  Result := True;
  if not MeowodyRunning() then
    exit;   // 没在运行：不启动任何进程，直接继续

  ExePath := ExpandConstant('{app}\meowody.exe');
  if FileExists(ExePath) then
  begin
    Log('Meowody 正在运行：调用 ' + ExePath + ' --exit 请求优雅退出');
    // `--exit` 不建窗口 / 不初始化 GUI，只通知已有实例并等它释放互斥体；
    // 成功退出返回 0，失败 / 超时返回非 0（退出码约定见 exit_request.rs）。
    if Exec(ExePath, '--exit', '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Log('meowody --exit 已返回，退出码 = ' + IntToStr(ResultCode))
    else
      Log('无法启动 meowody --exit（Exec 失败），将直接等待 / 回退');
  end
  else
    Log('未找到 ' + ExePath + '，跳过 --exit（旧版可能装在别处），直接等待 / 回退');

  // `--exit` 正常时已经等到了互斥体消失；这里再兜底最多 2 秒，覆盖旧版把 --exit 当未知
  // 参数转给已有实例后立即返回 0、但旧实例根本不退出的情况。
  if WaitForMeowodyExit(2000) then
  begin
    Sleep(250);  // 互斥体在 Session 析构最开头释放；给进程收尾 / 文件句柄关闭留一点余量
    Log('Meowody 已优雅退出（单实例互斥体已释放）');
    exit;
  end;

  // 走到这里 = 优雅退出没成功：旧版不认 `--exit`、实例卡死、或 exe 缺失。回退到系统级
  // 终止（仅作为最后手段，避免直接覆盖正在运行的 exe 失败）。
  Log('优雅退出未在超时内完成（旧版不支持 --exit 或进程卡死），回退到 taskkill /F /IM meowody.exe');
  Exec(ExpandConstant('{cmd}'), '/c taskkill /F /IM meowody.exe', '', SW_HIDE,
       ewWaitUntilTerminated, ResultCode);
  if WaitForMeowodyExit(1500) then
  begin
    Sleep(250);
    exit;
  end;
  Log('taskkill 后 Meowody 仍在运行（单实例互斥体仍存在）');
  Result := False;
end;

// 安装前检查：如果程序正在运行，先征得用户同意（静默安装不问）。
// 注意：`/SUPPRESSMSGBOXES` **不会**抑制 [Code] 里的 `MsgBox`（它只管 Inno 内建
// 的消息框）。所以静默安装时必须自己判 `WizardSilent` —— 否则自动化脚本会卡在
// 一个没人能点掉的对话框上。这个坑是在实测卸载时踩到的。
// 真正的关闭动作放在 PrepareToInstall（那时 {app} 已确定；而且用户在向导里取消安装时
// 不会白白把正在运行的程序关掉）。
function InitializeSetup(): Boolean;
begin
  Result := True;
  if MeowodyRunning() then
  begin
    if WizardSilent then
      Log('静默安装：开始安装前将用 --exit 优雅关闭正在运行的 Meowody')
    else if MsgBox(CustomMessage('AppRunningInstallPrompt'), mbConfirmation, MB_YESNO) = IDNO then
    begin
      Result := False;
      exit;
    end;
  end;
end;

// 安装真正开始前（用户在 Ready 页点了「安装」后，文件复制之前）优雅退出旧实例。
// 返回非空字符串 = 中止安装并把该消息显示给用户（例如进程杀不掉，继续只会覆盖失败）。
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not StopRunningMeowody() then
    Result := CustomMessage('InstallCloseFailed');
end;

// 卸载前同样先优雅退出正在运行的实例：否则 uninstaller 删不掉被占用的 meowody.exe，
// 还可能留下半删状态。能正常收尾（写盘 / 停 worker / 释放互斥体）时不算「破坏卸载」。
// 返回 False = 中止卸载（并提示原因）。
function InitializeUninstall(): Boolean;
begin
  Result := True;
  if not StopRunningMeowody() then
  begin
    Log('卸载前无法关闭正在运行的 Meowody');
    if not UninstallSilent then
      MsgBox(CustomMessage('UninstallCloseFailed'), mbError, MB_OK);
    Result := False;
  end;
end;
