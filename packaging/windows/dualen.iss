; Inno Setup script for the Windows installer.
;   ISCC /DVersion=1.2.3 packaging\windows\dualen.iss
#ifndef Version
  #define Version "0.0.0"
#endif
#define Root "..\.."

[Setup]
AppId={{6F1C9C3E-5B7A-4D2E-9C41-8A2D7E5B4F13}
AppName=Dualen
AppVersion={#Version}
AppPublisher=Dualen
DefaultDirName={autopf}\Dualen
DisableProgramGroupPage=yes
; Installs for the current user, so no administrator prompt.
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.19041
SetupIconFile={#Root}\assets\dualen.ico
UninstallDisplayIcon={app}\dualen.exe
OutputDir={#Root}\dist
OutputBaseFilename=Dualen-{#Version}-windows-x64-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; Flags: unchecked
Name: "startup"; Description: "Start Dualen when I sign in"; Flags: unchecked

[Files]
Source: "{#Root}\target\release\dualen.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Root}\target\release\ffmpeg.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Root}\target\release\ffmpeg-LICENSE.txt"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Dualen"; Filename: "{app}\dualen.exe"
Name: "{autodesktop}\Dualen"; Filename: "{app}\dualen.exe"; Tasks: desktopicon
Name: "{userstartup}\Dualen"; Filename: "{app}\dualen.exe"; Tasks: startup

[Run]
Filename: "{app}\dualen.exe"; Description: "Start Dualen"; Flags: nowait postinstall skipifsilent
