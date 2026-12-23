#ifndef MyAppVersion
  #define MyAppVersion "0.2.0"
#endif

#ifndef StageDir
  #define StageDir "..\dist\stage"
#endif

#ifndef OutputDir
  #define OutputDir "..\dist"
#endif

[Setup]
AppId={{D9C6A4E2-7B3F-4F2A-9D81-5E2C8A1B4F73}
AppName=RustPlay
AppVersion={#MyAppVersion}
AppPublisher=RustPlay
AppPublisherURL=https://github.com/napaDD/rust-air-play
AppSupportURL=https://github.com/napaDD/rust-air-play/issues
DefaultDirName={autopf}\RustPlay
DefaultGroupName=RustPlay
DisableProgramGroupPage=yes
LicenseFile=..\LICENSE
SetupIconFile=..\assets\icons\app-icon.ico
UninstallDisplayIcon={app}\RustPlay.exe
UninstallDisplayName=RustPlay
OutputDir={#OutputDir}
OutputBaseFilename=RustPlay-Setup
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin
CloseApplications=yes
RestartApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "firewall"; Description: "Allow RustPlay through Windows Firewall (Private networks)"; GroupDescription: "Network:"

[Files]
Source: "{#StageDir}\RustPlay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#StageDir}\LICENSE*"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\PROVENANCE.md"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\RustPlay"; Filename: "{app}\RustPlay.exe"
Name: "{autodesktop}\RustPlay"; Filename: "{app}\RustPlay.exe"; Tasks: desktopicon

[Run]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""RustPlay (AirPlay Receiver)"""; Flags: runhidden waituntilterminated; Tasks: firewall
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""RustPlay (AirPlay Receiver)"" dir=in action=allow program=""{app}\RustPlay.exe"" enable=yes profile=private"; Flags: runhidden waituntilterminated; Tasks: firewall
Filename: "{app}\RustPlay.exe"; Description: "{cm:LaunchProgram,RustPlay}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\RustPlay.exe"; Flags: nowait skipifnotsilent; Check: HasLaunchParam

[UninstallRun]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""RustPlay (AirPlay Receiver)"""; Flags: runhidden waituntilterminated; RunOnceId: "RemoveRustPlayFirewallRule"

[Code]
function HasLaunchParam: Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
  begin
    if CompareText(ParamStr(I), '/LAUNCH') = 0 then
    begin
      Result := True;
      Exit;
    end;
  end;
end;
