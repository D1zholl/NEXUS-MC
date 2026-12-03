; NEXUS MC - Windows installer script (Inno Setup 6)
; Build: ISCC.exe installer\nexus-mc.iss
; Output: dist\NEXUS-MC-Setup-<version>.exe

#define AppName "NEXUS MC"
#define AppVersion "0.1.0"
#define AppPublisher "NEXUS MC contributors"
#define AppExe "nexus-mc.exe"
#define AppId "{{9B294261-C038-4DC5-B71C-CF2435BC4EF3}"

[Setup]
AppId={#AppId}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppCopyright=Copyright (C) 2026 {#AppPublisher}
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=commandline
OutputDir=..\dist
OutputBaseFilename=NEXUS-MC-Setup-{#AppVersion}
SetupIconFile=nexus-mc.ico
UninstallDisplayIcon={app}\nexus-mc.ico
UninstallDisplayName={#AppName}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
LicenseFile=..\LICENSE
CloseApplications=yes
RestartApplications=no
UsePreviousLanguage=no
VersionInfoVersion={#AppVersion}.0
VersionInfoProductVersion={#AppVersion}
VersionInfoCompany={#AppPublisher}
VersionInfoDescription={#AppName} Setup
VersionInfoProductName={#AppName}

[Languages]
Name: "russian"; MessagesFile: "compiler:Languages\Russian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
russian.WebView2Missing=Для работы {#AppName} требуется Microsoft Edge WebView2 Runtime. Обычно он уже установлен в Windows 10/11. Если лаунчер не запускается, установите WebView2 с https://developer.microsoft.com/microsoft-edge/webview2/
english.WebView2Missing={#AppName} requires Microsoft Edge WebView2 Runtime. It is usually preinstalled on Windows 10/11. If the launcher does not start, install WebView2 from https://developer.microsoft.com/microsoft-edge/webview2/

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\nexus-mc.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\target\release\server_tool.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "nexus-mc.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\README.md"; DestDir: "{app}"; Flags: ignoreversion isreadme
Source: "..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\nexus-mc.ico"; Comment: "Minecraft Java Edition launcher"
Name: "{group}\{cm:UninstallProgram,{#AppName}}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExe}"; IconFilename: "{app}\nexus-mc.ico"; Comment: "Minecraft Java Edition launcher"; Tasks: desktopicon

[Run]
Filename: "{app}\{#AppExe}"; Description: "{cm:LaunchProgram,{#AppName}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  WebView2ClientKey = 'Software\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}';

function WebView2Installed: Boolean;
var
  Version: String;
begin
  Result :=
    (RegQueryStringValue(HKCU, WebView2ClientKey, 'pv', Version) and (Version <> '')) or
    (RegQueryStringValue(HKLM, WebView2ClientKey, 'pv', Version) and (Version <> '')) or
    (RegQueryStringValue(HKLM, 'Software\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Version) and (Version <> ''));
end;

function InitializeSetup: Boolean;
begin
  Result := True;
  if not WebView2Installed then
    SuppressibleMsgBox(ExpandConstant('{cm:WebView2Missing}'), mbInformation, MB_OK, IDOK);
end;
