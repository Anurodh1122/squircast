; SquirCast installer (Inno Setup 6.3 or newer). Per user, no administrator rights.
; From the repository root:
;   cargo build --release
;   pwsh installer/notices.ps1
;   iscc installer/squircast.iss
; Output: installer/out/squircast-setup-<version>.exe

#define AppName "SquirCast"
#define ExeName "squircast.exe"
#define Exe "..\target\release\" + ExeName

; These repeat crates/ui/src/shell.rs. installer/check.ps1 fails when they differ.
#define WindowClass "SquircastWindow"
#define MutexName "Local\squircast"
#define RunValue "SquirCast"
; WM_APP + 2, and the command that quits (lifts fingers, restores the phone, exits).
#define WmShell "32770"
#define CmdQuit "3"

#if !FileExists(AddBackslash(SourcePath) + Exe)
  #error target\release\squircast.exe is missing: build it first
#endif
#define Major
#define Minor
#define Patch
#define Build
#expr GetVersionComponents(AddBackslash(SourcePath) + Exe, Major, Minor, Patch, Build)
#define AppVersion Str(Major) + "." + Str(Minor) + "." + Str(Patch)
#if AppVersion == "0.0.0"
  #error squircast.exe has no version resource (VERSIONINFO), so the version cannot be read
#endif

[Setup]
; Never change AppId: upgrades and the uninstaller are found by it.
AppId={{7C1E9A52-3B64-4F0D-9E2A-5D8B1C6F4A73}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
VersionInfoVersion={#AppVersion}
PrivilegesRequired=lowest
DefaultDirName={autopf}\{#AppName}
DisableProgramGroupPage=yes
DisableDirPage=auto
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
LicenseFile=..\LICENSE
SetupIconFile=..\assets\squircast.ico
UninstallDisplayIcon={app}\squircast.ico
OutputDir=out
OutputBaseFilename=squircast-setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
; The app is asked to quit by the code below. The Restart Manager would only send WM_CLOSE,
; which only turns the app off.
CloseApplications=no

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked
; Offered on a first install only: afterwards the tray menu owns this setting.
Name: "autostart"; Description: "Start with Windows (in the tray)"; Flags: unchecked; Check: not IsUpgrade

[Files]
Source: "{#Exe}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\assets\squircast.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "out\THIRD_PARTY_NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\{#ExeName}"; IconFilename: "{app}\squircast.ico"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#ExeName}"; IconFilename: "{app}\squircast.ico"; Tasks: desktopicon

[Registry]
; The same value the app's tray menu writes. Removed by the uninstaller code, whoever wrote it.
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#RunValue}"; ValueData: """{app}\{#ExeName}"" --tray"; Tasks: autostart

[Run]
Filename: "{app}\{#ExeName}"; Description: "Start {#AppName}"; Flags: nowait postinstall skipifsilent

[Code]
const
  RunKey = 'Software\Microsoft\Windows\CurrentVersion\Run';
  UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\{7C1E9A52-3B64-4F0D-9E2A-5D8B1C6F4A73}_is1';
  PackagesKey = 'Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages';

function IsUpgrade: Boolean;
begin
  Result := RegKeyExists(HKCU, UninstallKey);
end;

// Asks a running copy to quit and waits for it. Never kills it: quitting is what gives the
// phone its brightness and sound back.
function CloseApp: Boolean;
var
  Wnd: HWND;
  I: Integer;
begin
  for I := 1 to 60 do
  begin
    if not CheckForMutexes('{#MutexName}') then
    begin
      // The file is freed a moment after the name.
      if I > 1 then Sleep(500);
      Result := True;
      exit;
    end;
    // Repeated now and then: the window may not exist yet if the app is just starting.
    if (I mod 10) = 1 then
    begin
      Wnd := FindWindowByClassName('{#WindowClass}');
      if Wnd <> 0 then PostMessage(Wnd, {#WmShell}, {#CmdQuit}, 0);
    end;
    Sleep(250);
  end;
  Result := not CheckForMutexes('{#MutexName}');
end;

function PackageInstalled(Prefix: String): Boolean;
var
  Names: TArrayOfString;
  I: Integer;
begin
  Result := False;
  if RegGetSubkeyNames(HKCU, PackagesKey, Names) then
    for I := 0 to GetArrayLength(Names) - 1 do
      if Pos(Lowercase(Prefix), Lowercase(Names[I])) = 1 then
      begin
        Result := True;
        exit;
      end;
end;

// A warning only: both can be installed afterwards.
procedure CheckPrerequisites;
var
  Missing: String;
begin
  Missing := '';
  if not PackageInstalled('AppleInc.AppleDevices_') and
     not RegKeyExists(HKLM, 'SYSTEM\CurrentControlSet\Services\Apple Mobile Device Service') then
    Missing := Missing + '- Apple Devices app (Microsoft Store). SquirCast reaches the iPhone through it.' + #13#10;
  if not PackageInstalled('Microsoft.HEVCVideoExtension') then
    Missing := Missing + '- HEVC Video Extensions (Microsoft Store), recommended. Without it SquirCast asks the iPhone for H.264 instead.' + #13#10;
  if Missing <> '' then
    SuppressibleMsgBox('SquirCast also needs the following, which was not found on this PC:' + #13#10#13#10 +
      Missing + #13#10 + 'Setup will continue. Install it before you start SquirCast.', mbInformation, MB_OK, IDOK);
end;

function InitializeSetup: Boolean;
begin
  CheckPrerequisites;
  Result := True;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not CloseApp then
    Result := 'SquirCast is still running. Quit it from its tray icon, then run Setup again.';
end;

function InitializeUninstall: Boolean;
begin
  Result := CloseApp;
  if not Result then
    SuppressibleMsgBox('SquirCast is still running. Quit it from its tray icon, then uninstall again.', mbError, MB_OK, IDOK);
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data: String;
begin
  if CurUninstallStep <> usPostUninstall then exit;
  RegDeleteValue(HKCU, RunKey, '{#RunValue}');
  Data := ExpandConstant('{localappdata}\squircast');
  // Silent uninstalls keep the data. A message box alone would still show with /VERYSILENT.
  if DirExists(Data) and not UninstallSilent then
    if SuppressibleMsgBox('Also delete SquirCast''s settings, logs and downloaded files?' + #13#10#13#10 + Data,
         mbConfirmation, MB_YESNO or MB_DEFBUTTON2, IDNO) = IDYES then
      DelTree(Data, True, True, True);
end;
