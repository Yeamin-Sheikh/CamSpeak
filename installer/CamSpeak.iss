; Inno Setup 6 installer script for CamSpeak (Windows 11 x64)
; Bundles camspeak.exe, pure-Rust camspeak_vcam.dll COM server, WHQL-signed VB-CABLE virtual mic,
; and Android ADB binaries for zero-config USB + Wi-Fi setup.

#ifndef MyAppVersion
  #define MyAppVersion "1.0.2"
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
CloseApplications=force
RestartApplications=no
UsedUserAreasWarning=no

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "Create a Desktop shortcut"; GroupDescription: "Additional shortcuts:"
Name: "startup"; Description: "Start CamSpeak silently in the System Tray with Windows (enables instant auto-connect for meetings)"; GroupDescription: "Startup:"

[Files]
Source: "..\target\release\camspeak.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\camspeak_vcam.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\logo\camspeak.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\drivers\vbcable\*"; DestDir: "{app}\drivers\vbcable"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\drivers\adb\*"; DestDir: "{app}\drivers\adb"; Flags: ignoreversion recursesubdirs createallsubdirs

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
Filename: "{app}\camspeak.exe"; Parameters: "--uninstall-drivers --elevated"; Flags: runhidden waituntilterminated; RunOnceId: "UnregCamSpeak"

[Code]
// Stop any running CamSpeak tray instance before overwriting binaries during an in-app update.
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ResultCode: Integer;
begin
  Exec(ExpandConstant('{sys}\taskkill.exe'), '/F /IM camspeak.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Sleep(400);
  Result := '';
end;
