; Inno Setup 6 installer script for CamSpeak (Windows 11 x64)
; Bundles camspeak.exe, pure-Rust camspeak_vcam.dll COM server, WHQL-signed VB-CABLE virtual mic,
; and Android ADB binaries for zero-config USB + Wi-Fi setup.

#ifndef MyAppVersion
  #define MyAppVersion "1.1.2"
#endif

[Setup]
AppId={{9A3E51C7-4D2B-4B9E-B1F8-7E5C2D1A6F40}
AppName=CamSpeak
AppVersion={#MyAppVersion}
AppVerName=CamSpeak {#MyAppVersion}
AppPublisher=SheikhTech
AppPublisherURL=https://camspeak.sheikhtech.workers.dev
AppSupportURL=https://github.com/Yeamin-Sheikh/CamSpeak/issues
AppUpdatesURL=https://camspeak.sheikhtech.workers.dev
DefaultDirName={autopf}\CamSpeak
DefaultGroupName=CamSpeak
DisableProgramGroupPage=yes
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.22000
OutputDir=..\dist
OutputBaseFilename=CamSpeak-Setup-{#MyAppVersion}
SetupIconFile=..\assets\logo\camspeak.ico
UninstallDisplayIcon={app}\camspeak.exe
UninstallDisplayName=CamSpeak
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
; Always default both Desktop shortcut and Start in System Tray to checked even on upgrades,
; and stop any background CamSpeak instance cleanly in InitializeSetup before Inno checks file locks.
UsePreviousTasks=no
CloseApplications=no
RestartApplications=no
UsedUserAreasWarning=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a Desktop shortcut"; GroupDescription: "Additional shortcuts:"
Name: "startup"; Description: "Start CamSpeak automatically in the System Tray with Windows (recommended)"; GroupDescription: "Startup:"

[Files]
Source: "..\target\release\camspeak.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\camspeak_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion restartreplace
Source: "..\assets\logo\camspeak.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\drivers\vbcable\*"; DestDir: "{app}\drivers\vbcable"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\drivers\adb\*"; DestDir: "{app}\drivers\adb"; Flags: ignoreversion restartreplace recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\CamSpeak"; Filename: "{app}\camspeak.exe"; IconFilename: "{app}\camspeak.ico"; Comment: "Encrypted Android webcam and microphone for Windows 11"
Name: "{autodesktop}\CamSpeak"; Filename: "{app}\camspeak.exe"; IconFilename: "{app}\camspeak.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "CamSpeak"; ValueData: """{app}\camspeak.exe"" --minimized"; Flags: uninsdeletevalue; Tasks: startup

[Run]
Filename: "{app}\camspeak.exe"; Parameters: "--setup --elevated"; StatusMsg: "Registering CamSpeak Virtual Camera, Virtual Microphone, and firewall rules..."; Flags: runhidden waituntilterminated
Filename: "{app}\camspeak.exe"; Description: "Launch CamSpeak"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM camspeak.exe"; Flags: runhidden; RunOnceId: "KillCamSpeak"
Filename: "{sys}\taskkill.exe"; Parameters: "/F /IM adb.exe"; Flags: runhidden; RunOnceId: "KillAdb"
Filename: "{app}\camspeak.exe"; Parameters: "--uninstall-drivers --elevated"; Flags: runhidden waituntilterminated; RunOnceId: "UnregCamSpeak"

[Code]
// Force-stops any background CamSpeak and bundled ADB processes WITHOUT `/T` tree-kill.
// Important: when the in-app updater inside `camspeak.exe` launches this installer, Windows
// records `camspeak.exe` as the installer's parent PID; passing `/T` to taskkill would walk
// the process tree and kill this installer itself before the wizard ever opens.
procedure StopRunningCamSpeak;
var
  ResultCode: Integer;
  Tries: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM camspeak.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM adb.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  for Tries := 1 to 25 do
  begin
    Exec(ExpandConstant('{sys}\cmd.exe'), '/C tasklist /FI "IMAGENAME eq camspeak.exe" 2>nul | find /I "camspeak.exe" >nul', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
    if ResultCode <> 0 then
      Break;
    Sleep(200);
  end;
  // Brief settle window so Windows FrameServer releases camspeak_vcam.dll cleanly.
  Sleep(500);
end;

function InitializeSetup(): Boolean;
begin
  StopRunningCamSpeak;
  Result := True;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningCamSpeak;
  Result := '';
end;
