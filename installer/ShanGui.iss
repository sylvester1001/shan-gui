; ShanGui (山鬼) Windows 11 x64 Installer Script (Inno Setup 6)
;
; Build via scripts\build-installer.ps1 or directly with:
;   ISCC.exe /DAppVersion=1.0.0 /DAppVersionNumeric=1.0.0.0 installer\ShanGui.iss

#define MyAppName        "ShanGui"
#define MyAppDisplayName "ShanGui (山鬼)"
#define MyAppPublisher   "ShanGui"
#define MyAppExeName     "ShanGui.exe"

#ifndef AppVersion
  #define AppVersion "0.1.0"
#endif

#ifndef AppVersionNumeric
  #define AppVersionNumeric "0.1.0.0"
#endif

; Use bundled ChineseSimplified.isl (Inno Setup 6.5+) or a local copy if present;
; fall back gracefully to Default.isl so older Inno Setup 6.x installations still compile.
#if FileExists(AddBackslash(CompilerPath) + "Languages\ChineseSimplified.isl")
  #define ChineseSimplifiedIsl "compiler:Languages\ChineseSimplified.isl"
#elif FileExists("Languages\ChineseSimplified.isl")
  #define ChineseSimplifiedIsl "Languages\ChineseSimplified.isl"
#else
  #pragma warning "ChineseSimplified.isl not found; falling back to compiler:Default.isl for built-in wizard text (install Inno Setup 6.5+ or add Languages\ChineseSimplified.isl)"
  #define ChineseSimplifiedIsl "compiler:Default.isl"
#endif

[Setup]
AppId={{8F5C3D2A-7B9E-4E1A-A6D4-3C8B2F1E9A05}
AppName={#MyAppName}
AppVerName={#MyAppDisplayName} {#AppVersion}
AppVersion={#AppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
AllowNoIcons=yes
PrivilegesRequired=admin
#if VER >= 0x06030000
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#else
ArchitecturesAllowed=x64
ArchitecturesInstallIn64BitMode=x64
#endif
MinVersion=10.0.22000
OutputDir=..\dist
OutputBaseFilename=ShanGui-Setup-{#AppVersion}
#if FileExists("..\assets\shan-gui.ico")
SetupIconFile=..\assets\shan-gui.ico
#endif
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppDisplayName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
UsePreviousAppDir=yes
UsePreviousTasks=yes
ShowLanguageDialog=auto
LanguageDetectionMethod=uilanguage
; We manage clean process shutdown and native taskbar restoration ourselves in [Code]/[UninstallRun].
CloseApplications=no
RestartApplications=no
VersionInfoVersion={#AppVersionNumeric}
VersionInfoProductName={#MyAppName}
VersionInfoProductVersion={#AppVersion}
VersionInfoDescription=ShanGui Windows Taskbar Installer

[Languages]
; Chinese Simplified listed first so it serves as the default language.
Name: "chinesesimplified"; MessagesFile: "{#ChineseSimplifiedIsl}"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
chinesesimplified.TaskGroupIcons=附加图标:
chinesesimplified.TaskDesktopIcon=创建桌面快捷方式
chinesesimplified.TaskGroupStartup=启动选项:
chinesesimplified.TaskAutostart=登录 Windows 时自动启动 ShanGui
chinesesimplified.TaskGroupBroker=提权辅助服务 (推荐):
chinesesimplified.TaskRegisterBroker=注册提权 Broker 计划任务 (支持无 UAC 弹窗操作管理员窗口与托盘)
chinesesimplified.StatusRegisterBroker=正在注册并启动 ShanGui 提权 Broker 计划任务...
chinesesimplified.LaunchApp=立即启动 %1

english.TaskGroupIcons=Additional icons:
english.TaskDesktopIcon=Create a desktop shortcut
english.TaskGroupStartup=Startup options:
english.TaskAutostart=Start ShanGui automatically when signing in to Windows
english.TaskGroupBroker=Elevated helper service (recommended):
english.TaskRegisterBroker=Register elevated Broker Scheduled Task (manages elevated windows & tray icons without UAC prompts)
english.StatusRegisterBroker=Registering and starting ShanGui elevated Broker Scheduled Task...
english.LaunchApp=Launch %1 now

[Tasks]
Name: "desktopicon"; Description: "{cm:TaskDesktopIcon}"; GroupDescription: "{cm:TaskGroupIcons}"; Flags: unchecked
Name: "autostart"; Description: "{cm:TaskAutostart}"; GroupDescription: "{cm:TaskGroupStartup}"
Name: "registerbroker"; Description: "{cm:TaskRegisterBroker}"; GroupDescription: "{cm:TaskGroupBroker}"

[Files]
Source: "..\target\release\ShanGui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "register-broker-task.ps1"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
; Matches src/taskbar/shell/autostart.rs (HKCU\Software\Microsoft\Windows\CurrentVersion\Run\ShanGui).
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "ShanGui"; ValueData: """{app}\{#MyAppExeName}"""; Tasks: autostart; Flags: uninsdeletevalue

[Run]
; Register and immediately start the elevated Broker Scheduled Task (runs as admin during Setup).
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\register-broker-task.ps1"" -Action Install -ExePath ""{app}\{#MyAppExeName}"""; StatusMsg: "{cm:StatusRegisterBroker}"; Tasks: registerbroker; Flags: runhidden waituntilterminated
; CRITICAL: Launch the taskbar UI as the non-elevated original user (Medium integrity),
; while only the Scheduled Task runs `ShanGui.exe --broker` elevated (High integrity).
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchApp,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
; 1. Restore the native Windows taskbar and desktop work area before deleting binaries.
Filename: "{app}\{#MyAppExeName}"; Parameters: "--restore-taskbar"; Flags: runhidden waituntilterminated; RunOnceId: "RestoreNativeTaskbar"
; 2. Stop and unregister the elevated Broker Scheduled Task and any `--broker` process.
Filename: "{sys}\WindowsPowerShell\v1.0\powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File ""{app}\register-broker-task.ps1"" -Action Uninstall"; Flags: runhidden waituntilterminated; RunOnceId: "UnregisterBrokerTask"

[Code]
const
  AutostartRunSubkey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  AutostartValueName = 'ShanGui';

function GetPowerShellExe(): String;
begin
  Result := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
end;

procedure StopShanGuiProcesses(IncludeBroker: Boolean);
var
  FilterExpr: String;
  StopTaskCmd: String;
  Params: String;
  ResultCode: Integer;
begin
  if IncludeBroker then
  begin
    StopTaskCmd :=
      'Stop-ScheduledTask -TaskPath ''\ShanGui\'' -TaskName ''ShanGui Broker''; ' +
      'Stop-ScheduledTask -TaskPath ''\'' -TaskName ''ShanGui Broker''; ';
    FilterExpr :=
      '$_.Name -ieq ''ShanGui.exe'' -and ' +
      '($null -eq $_.CommandLine -or $_.CommandLine -notmatch ''(?i)(?:^|\s)--restore-taskbar(?:\s|$)'')';
  end
  else
  begin
    StopTaskCmd := '';
    FilterExpr :=
      '$_.Name -ieq ''ShanGui.exe'' -and ' +
      '($null -eq $_.CommandLine -or $_.CommandLine -notmatch ''(?i)(?:^|\s)--(broker|restore-taskbar)(?:\s|$)'')';
  end;

  Params :=
    '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -Command "' +
    '$ErrorActionPreference = ''SilentlyContinue''; ' +
    StopTaskCmd +
    '$targets = @(Get-CimInstance Win32_Process | Where-Object { ' + FilterExpr + ' }); ' +
    'foreach ($p in $targets) { ' +
      '$gp = Get-Process -Id $p.ProcessId; ' +
      'if ($gp -and $gp.MainWindowHandle -ne 0) { [void]$gp.CloseMainWindow() } ' +
    '}; ' +
    'if ($targets.Count -gt 0) { ' +
      'Start-Sleep -Milliseconds 1500; ' +
      'foreach ($p in $targets) { Stop-Process -Id $p.ProcessId -Force }; ' +
      'Start-Sleep -Milliseconds 500 ' +
    '}"';

  if not Exec(GetPowerShellExe(), Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Log('Warning: Failed to invoke PowerShell to stop running ShanGui processes.');
end;

procedure RunRestoreTaskbarIfInstalled();
var
  InstalledExe: String;
  ResultCode: Integer;
begin
  InstalledExe := ExpandConstant('{app}\{#MyAppExeName}');
  if FileExists(InstalledExe) then
  begin
    if not Exec(InstalledExe, '--restore-taskbar', ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) then
      Log('Warning: Failed to run --restore-taskbar before file replacement.');
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  // Stop any running taskbar UI and elevated broker cleanly before upgrading/replacing files,
  // and restore the native taskbar so the desktop stays usable while files are updated.
  // User configuration in %AppData%\ShanGui\config.toml is preserved untouched.
  StopShanGuiProcesses(True);
  RunRestoreTaskbarIfInstalled();
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  ScriptPath: String;
  Params: String;
  ResultCode: Integer;
begin
  if CurStep = ssPostInstall then
  begin
    // If the user explicitly unchecked the Broker task during a reinstall/upgrade,
    // remove any previously registered Broker Scheduled Task so state matches selection.
    if not WizardIsTaskSelected('registerbroker') then
    begin
      ScriptPath := ExpandConstant('{app}\register-broker-task.ps1');
      if FileExists(ScriptPath) then
      begin
        Params :=
          '-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden ' +
          '-File "' + ScriptPath + '" -Action Uninstall';
        if not Exec(GetPowerShellExe(), Params, ExpandConstant('{app}'), SW_HIDE, ewWaitUntilTerminated, ResultCode) then
          Log('Warning: Failed to unregister previous Broker Scheduled Task.');
      end;
    end;
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    // Stop running UI instances first so [UninstallRun]'s `--restore-taskbar` sees the owner
    // has exited and restores the exact saved native taskbar state and work area.
    StopShanGuiProcesses(False);

    // Always clean up the HKCU Run entry even if the user enabled autostart inside the app
    // after installation rather than via the installer task checkbox.
    RegDeleteValue(HKEY_CURRENT_USER, AutostartRunSubkey, AutostartValueName);
  end;
end;
