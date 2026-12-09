; Inno Setup 6 script for Iris (Windows 11 x86_64)
; Compiled in CI via:
;   ISCC.exe /DMyAppVersion=<version> /DStagingDir=..\.tmp\win-staging packaging\iris.iss

#ifndef MyAppVersion
  #define MyAppVersion "1.3.0"
#endif

#ifndef StagingDir
  #define StagingDir "..\.tmp\win-staging"
#endif

[Setup]
; Fixed GUID for in-place upgrades without duplicate entries in Installed Apps
AppId={{9F4C2B7E-6A1D-4E8B-8C3A-2F5E9D1A7B40}
AppName=Iris
AppVersion={#MyAppVersion}
AppVerName=Iris {#MyAppVersion}
AppPublisher=NewtonH725
AppPublisherURL=https://github.com/NewtonH725/iris
AppSupportURL=https://github.com/NewtonH725/iris/issues
AppUpdatesURL=https://github.com/NewtonH725/iris/releases
PrivilegesRequired=lowest
DefaultDirName={autopf}\Iris
DefaultGroupName=Iris
DisableProgramGroupPage=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir=..\.tmp
OutputBaseFilename=Iris-Setup-x86_64
SetupIconFile=io.github.newtonh725.Iris.ico
UninstallDisplayIcon={app}\iris.exe
UninstallDisplayName=Iris
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ShowLanguageDialog=auto
CloseApplications=force
CloseApplicationsFilter=*.exe,*.dll
RestartApplications=no
ChangesAssociations=yes

[Languages]
Name: "italian"; MessagesFile: "compiler:Languages\Italian.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "associate_raw"; Description: "Associa i file foto RAW (.raf, .dng, .arw, .nef, .cr2, .cr3, .orf, .rw2, .pef, .srw)"; GroupDescription: "Integrazione sistema:"

[Files]
Source: "{#StagingDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\Iris"; Filename: "{app}\iris.exe"
Name: "{autodesktop}\Iris"; Filename: "{app}\iris.exe"; Tasks: desktopicon

[Registry]
; ProgID Iris.RawPhoto (per-user HKCU, no UAC required)
Root: HKCU; Subkey: "Software\Classes\Iris.RawPhoto"; ValueType: string; ValueName: ""; ValueData: "Foto RAW (Iris)"; Flags: uninsdeletekey; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Iris.RawPhoto\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\iris.exe,0"; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Iris.RawPhoto\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\iris.exe"" ""%1"""; Tasks: associate_raw

; Register "Apri con" (Open With) SupportedTypes for RAW formats only (leaves JPEG/PNG untouched)
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe"; ValueType: string; ValueName: "FriendlyAppName"; ValueData: "Iris"; Flags: uninsdeletekey; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\iris.exe"" ""%1"""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".raf"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".dng"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".arw"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".nef"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".cr2"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".cr3"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".orf"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".rw2"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".pef"; ValueData: ""; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\Applications\iris.exe\SupportedTypes"; ValueType: string; ValueName: ".srw"; ValueData: ""; Tasks: associate_raw

; RAW extension associations (default ProgID + OpenWithProgids)
Root: HKCU; Subkey: "Software\Classes\.raf"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.raf\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.dng"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.dng\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.arw"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.arw\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.nef"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.nef\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.cr2"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.cr2\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.cr3"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.cr3\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.orf"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.orf\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.rw2"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.rw2\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.pef"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.pef\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.srw"; ValueType: string; ValueName: ""; ValueData: "Iris.RawPhoto"; Flags: uninsdeletevalue; Tasks: associate_raw
Root: HKCU; Subkey: "Software\Classes\.srw\OpenWithProgids"; ValueType: string; ValueName: "Iris.RawPhoto"; ValueData: ""; Flags: uninsdeletevalue; Tasks: associate_raw

[Run]
Filename: "{app}\iris.exe"; Description: "Avvia Iris"; WorkingDir: "{app}"; Flags: nowait postinstall skipifsilent
Filename: "{app}\iris.exe"; WorkingDir: "{app}"; Flags: nowait; Check: IsAutoUpdate

[Code]
function IsAutoUpdate(): Boolean;
begin
  Result := ExpandConstant('{param:AUTOUPDATE|0}') = '1';
end;
