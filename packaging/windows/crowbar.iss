; Crowbar Explorer: the Windows installer and uninstaller (Inno Setup 6).
;
; Build (after cargo build --release -p crowbar-app -p crowbar-helper):
;   ISCC.exe /DAppVersion=1.16.0 packaging\windows\crowbar.iss
; Output: target\installer\CrowbarExplorer-<version>-setup-x64.exe
;
; Two ways to install, picked in the first dialog (or /ALLUSERS, /CURRENTUSER):
; - For everyone (administrator): Program Files, and optionally the index
;   service (instant search on every drive) through crowbar-helper install.
; - Just for me (no administrator): %LOCALAPPDATA%\Programs, no service;
;   search then walks folders, or the app can be run as administrator.
;
; Silent: setup.exe /VERYSILENT /ALLUSERS /TASKS="indexservice"
;         unins000.exe /VERYSILENT        (keeps the user's settings)
;
; "Open folders in Crowbar" (View menu, crowbar --set-explorer) writes keys
; in the user's HKCU only; the uninstaller takes them back, so folders do
; not try to open in a Crowbar that is gone.

#define AppName "Crowbar Explorer"
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif

[Setup]
AppId={{2C149F36-3F6D-4DB3-BC8A-E0FF638ADF3B}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppName}
AppPublisherURL=https://github.com/M4vm/crowbar-explorer
VersionInfoVersion={#AppVersion}
DefaultDirName={autopf}\Crowbar Explorer
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
DisableReadyPage=no
PrivilegesRequired=admin
PrivilegesRequiredOverridesAllowed=dialog commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Windows 10 1809
MinVersion=10.0.17763
OutputDir=..\..\target\installer
OutputBaseFilename=CrowbarExplorer-{#AppVersion}-setup-x64
SetupIconFile=..\..\assets\crowbar.ico
UninstallDisplayIcon={app}\crowbar.exe
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Tasks]
Name: desktopicon; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"; Flags: unchecked
Name: indexservice; Description: "Install the index service: instant search on every drive (a small background service that reads the drives' file tables)"; GroupDescription: "Search:"; Check: IsAdminInstallMode

[Files]
Source: "{#BinDir}\crowbar.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\crowbar-helper.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion
Source: "..\..\assets\material-icons\LICENSE"; DestDir: "{app}\licenses"; DestName: "material-icon-theme.txt"; Flags: ignoreversion
Source: "..\..\assets\fonts\LICENSE-fluent-system-icons.txt"; DestDir: "{app}\licenses"; DestName: "fluent-system-icons.txt"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\crowbar.exe"; Comment: "A fast file explorer"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\crowbar.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\crowbar.exe"; Description: "Open {#AppName}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[UninstallRun]
; Folders, drives and Win+E open in File Explorer again. Runs as the account
; uninstalling (runasoriginaluser is [Run] only): the user's own, also when
; Windows' elevation prompt was for the same account. Another account's
; keys stay; their Crowbar offers to fix them, if any is left.
Filename: "{app}\crowbar.exe"; Parameters: "--unset-explorer"; Flags: runhidden waituntilterminated; RunOnceId: "UnsetExplorer"
; Stops and removes the service and its index in ProgramData (nothing if
; there is none). Only an administrator install can have one. The helper
; itself is a file of this install: deleted with the others, not by it.
Filename: "{app}\crowbar-helper.exe"; Parameters: "uninstall --keep-exe"; Flags: runhidden waituntilterminated; RunOnceId: "RemoveIndexService"; Check: IsAdminInstallMode

[Code]
const
  ServiceName = 'CrowbarIndex';
  { crowbar.exe holds it while a window is open (crates/app/src/main.rs). }
  OpenMutex = 'CrowbarExplorerIsOpen';

var
  ServiceWasInstalled: Boolean;

function ServiceExists(): Boolean;
var
  Code: Integer;
begin
  Result := Exec(ExpandConstant('{sys}\sc.exe'), 'query ' + ServiceName, '',
    SW_HIDE, ewWaitUntilTerminated, Code) and (Code = 0);
end;

{ The service runs crowbar-helper.exe from Program Files: stop it before
  its file is replaced. It is started again after the files are in. }
function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Code: Integer;
begin
  Result := '';
  ServiceWasInstalled := IsAdminInstallMode() and ServiceExists();
  if ServiceWasInstalled then
  begin
    Log('Stopping the index service');
    Exec(ExpandConstant('{sys}\net.exe'), 'stop ' + ServiceName, '',
      SW_HIDE, ewWaitUntilTerminated, Code);
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Code: Integer;
begin
  if CurStep <> ssPostInstall then
    Exit;
  if not IsAdminInstallMode() then
    Exit;
  { An update keeps a service that was there, picked or not. }
  if not (WizardIsTaskSelected('indexservice') or ServiceWasInstalled) then
    Exit;
  WizardForm.StatusLabel.Caption := 'Starting the index service...';
  if not Exec(ExpandConstant('{app}\crowbar-helper.exe'), 'install', '',
    SW_HIDE, ewWaitUntilTerminated, Code) or (Code <> 0) then
    SuppressibleMsgBox('The index service could not be installed (code ' +
      IntToStr(Code) + '). Crowbar Explorer works without it; search then ' +
      'walks folders. To try again, run as administrator:' + #13#10 + ExpandConstant('"{app}\crowbar-helper.exe" install'),
      mbError, MB_OK, IDOK);
end;

{ An open Crowbar keeps its files from being removed: ask for it to be
  closed. A silent uninstall stops there, with nothing removed. Installing
  over an open one needs no question: Windows closes it (CloseApplications). }
function InitializeUninstall(): Boolean;
begin
  Result := True;
  while Result and CheckForMutexes(OpenMutex) do
    Result := SuppressibleMsgBox('{#AppName} is open. Close all its windows, then click OK to go on.',
      mbError, MB_OKCANCEL, IDCANCEL) = IDOK;
end;

{ Settings, tabs, saved searches and the thumbnail cache are the user's:
  asked about, and kept by a silent uninstall. }
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Data: String;
begin
  if CurUninstallStep <> usPostUninstall then
    Exit;
  Data := ExpandConstant('{localappdata}\Crowbar Explorer');
  if UninstallSilent() or not DirExists(Data) then
    Exit;
  { No line may start with #: the preprocessor reads those. }
  if MsgBox('Also remove your settings, tabs, saved searches and thumbnail cache?' + #13#10#13#10 +
    Data, mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
    DelTree(Data, True, True, True);
end;
