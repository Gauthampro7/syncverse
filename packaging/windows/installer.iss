; ==============================================================================
; Syncverse Windows Installer (Inno Setup 6 Script)
; Industry Standard Installation & Uninstallation Package
; ==============================================================================

#define MyAppName "Syncverse"
#ifndef MyAppVersion
#define MyAppVersion "1.9.0"
#endif
#define MyAppPublisher "Syncverse Project"
#define MyAppURL "https://github.com/Gauthampro7/syncverse"
#define MyAppExeName "syncverse.exe"
#define MyAppAssocPrefix "Syncverse"

[Setup]
; Unique AppId generated for Syncverse
AppId={{8B41FE19-D21F-43DE-875F-2D384D02C130}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
AppPublisherURL={#MyAppURL}
AppSupportURL={#MyAppURL}/issues
AppUpdatesURL={#MyAppURL}/releases
DefaultDirName={autopf}\Syncverse
DefaultGroupName={#MyAppName}
AllowNoIcons=yes
; 64-bit Windows requirement & Modern Wizard Style
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
WizardStyle=modern
WizardResizable=no
ShowLanguageDialog=auto

; Installer & Uninstaller Icons
SetupIconFile=..\..\assets\syncverse.ico
UninstallDisplayIcon={app}\{#MyAppExeName}

; Compression settings for high-efficiency packaging
Compression=lzma2/ultra64
SolidCompression=yes
InternalCompressLevel=ultra64

; Output directory and installer filename
OutputDir=..\..\target\windows-dist
OutputBaseFilename=Syncverse-Setup-v{#MyAppVersion}-x64

; Privileges: per-machine (Program Files) with elevation prompt if standard user
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog

; Clean uninstallation & shell association refresh
CloseApplications=yes
RestartApplications=no
ChangesAssociations=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "quicklaunchicon"; Description: "Create a Quick Launch icon"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked; OnlyBelowVersion: 6.1; Check: not IsAdminInstallMode
Name: "associate_media"; Description: "Associate Syncverse with supported media, playlist files (.mkv, .mp4, .m4v, .webm, .avi, .mov, .ts, .flv, .ogg, .ogv, .mp3, .flac, .wav, .opus, .aac, .mka, .m3u, .m3u8, .pls, .xspf), and syncverse:// links"; GroupDescription: "File Associations:"
Name: "firewall"; Description: "Allow Syncverse Watch Party through Windows Firewall (UDP)"; GroupDescription: "Network & Watch Party:"; Check: IsAdminInstallMode

[Files]
; Primary executable
Source: "..\..\target\release\{#MyAppExeName}"; DestDir: "{app}"; Flags: ignoreversion
; Supporting Assets
Source: "..\..\assets\syncverse.ico"; DestDir: "{app}\assets"; Flags: ignoreversion
; Any runtime dynamic link libraries present in target/release
Source: "..\..\target\release\*.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
; Documentation & License
Source: "..\..\README.md"; DestDir: "{app}"; DestName: "README.txt"; Flags: ignoreversion isreadme
Source: "..\..\AGENTS.md"; DestDir: "{app}"; DestName: "ARCHITECTURE.txt"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; IconFilename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Registry]
; Register Application in Windows App Paths (Enables Win+R > "syncverse")
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName}"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\{#MyAppExeName}"; ValueType: string; ValueName: "Path"; ValueData: "{app}"; Flags: uninsdeletekey

; Windows Default Programs Capabilities Registration
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities"; ValueType: string; ValueName: "ApplicationDescription"; ValueData: "Ultra-efficient standalone desktop media player and synchronized watch-party platform"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities"; ValueType: string; ValueName: "ApplicationIcon"; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities"; ValueType: string; ValueName: "ApplicationName"; ValueData: "{#MyAppName}"; Flags: uninsdeletekey

; Capabilities File Associations
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mkv"; ValueData: "{#MyAppAssocPrefix}.mkv"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp4"; ValueData: "{#MyAppAssocPrefix}.mp4"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".webm"; ValueData: "{#MyAppAssocPrefix}.webm"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".avi"; ValueData: "{#MyAppAssocPrefix}.avi"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mov"; ValueData: "{#MyAppAssocPrefix}.mov"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m4v"; ValueData: "{#MyAppAssocPrefix}.m4v"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ts"; ValueData: "{#MyAppAssocPrefix}.ts"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".flv"; ValueData: "{#MyAppAssocPrefix}.flv"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ogg"; ValueData: "{#MyAppAssocPrefix}.ogg"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".ogv"; ValueData: "{#MyAppAssocPrefix}.ogv"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mp3"; ValueData: "{#MyAppAssocPrefix}.mp3"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".flac"; ValueData: "{#MyAppAssocPrefix}.flac"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".wav"; ValueData: "{#MyAppAssocPrefix}.wav"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".opus"; ValueData: "{#MyAppAssocPrefix}.opus"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".aac"; ValueData: "{#MyAppAssocPrefix}.aac"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".mka"; ValueData: "{#MyAppAssocPrefix}.mka"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m3u"; ValueData: "{#MyAppAssocPrefix}.m3u"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".m3u8"; ValueData: "{#MyAppAssocPrefix}.m3u8"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".pls"; ValueData: "{#MyAppAssocPrefix}.pls"; Flags: uninsdeletevalue; Tasks: associate_media
Root: HKA; Subkey: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities\FileAssociations"; ValueType: string; ValueName: ".xspf"; ValueData: "{#MyAppAssocPrefix}.xspf"; Flags: uninsdeletevalue; Tasks: associate_media

; Registered Applications entry
Root: HKA; Subkey: "Software\RegisteredApplications"; ValueType: string; ValueName: "{#MyAppName}"; ValueData: "Software\{#MyAppPublisher}\{#MyAppName}\Capabilities"; Flags: uninsdeletevalue

; Explorer Context Menu & File Type Associations (.mkv)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mkv"; ValueType: string; ValueName: ""; ValueData: "Matroska Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mkv\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mkv\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.mp4)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp4"; ValueType: string; ValueName: ""; ValueData: "MPEG-4 Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp4\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp4\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.webm)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.webm"; ValueType: string; ValueName: ""; ValueData: "WebM Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.webm\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.webm\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.avi)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.avi"; ValueType: string; ValueName: ""; ValueData: "AVI Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.avi\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.avi\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.mov)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mov"; ValueType: string; ValueName: ""; ValueData: "QuickTime Movie File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mov\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mov\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.m4v)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m4v"; ValueType: string; ValueName: ""; ValueData: "M4V Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m4v\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m4v\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.ts)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ts"; ValueType: string; ValueName: ""; ValueData: "MPEG Transport Stream Video"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ts\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ts\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.flv)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flv"; ValueType: string; ValueName: ""; ValueData: "Flash Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flv\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flv\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.ogg)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogg"; ValueType: string; ValueName: ""; ValueData: "Ogg Media File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogg\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogg\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.ogv)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogv"; ValueType: string; ValueName: ""; ValueData: "Ogg Video File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogv\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.ogv\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.mp3)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp3"; ValueType: string; ValueName: ""; ValueData: "MP3 Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp3\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mp3\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.flac)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flac"; ValueType: string; ValueName: ""; ValueData: "FLAC Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flac\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.flac\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.wav)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.wav"; ValueType: string; ValueName: ""; ValueData: "WAV Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.wav\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.wav\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.opus)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.opus"; ValueType: string; ValueName: ""; ValueData: "Opus Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.opus\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.opus\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.aac)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.aac"; ValueType: string; ValueName: ""; ValueData: "AAC Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.aac\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.aac\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.mka)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mka"; ValueType: string; ValueName: ""; ValueData: "Matroska Audio File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mka\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.mka\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.m3u)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u"; ValueType: string; ValueName: ""; ValueData: "M3U Playlist File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.m3u8)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u8"; ValueType: string; ValueName: ""; ValueData: "M3U8 UTF-8 Playlist File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u8\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.m3u8\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.pls)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.pls"; ValueType: string; ValueName: ""; ValueData: "PLS Playlist File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.pls\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.pls\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Explorer Context Menu & File Type Associations (.xspf)
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.xspf"; ValueType: string; ValueName: ""; ValueData: "XSPF Playlist File"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.xspf\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\{#MyAppAssocPrefix}.xspf\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Custom URL Protocol Handler (syncverse://)
Root: HKA; Subkey: "Software\Classes\syncverse"; ValueType: string; ValueName: ""; ValueData: "URL:Syncverse Watch-Party Link"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\syncverse"; ValueType: string; ValueName: "URL Protocol"; ValueData: ""; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\syncverse\DefaultIcon"; ValueType: string; ValueName: ""; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey; Tasks: associate_media
Root: HKA; Subkey: "Software\Classes\syncverse\shell\open\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey; Tasks: associate_media

; Right-click "Play with Syncverse" context menu for all video files
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\video\shell\Syncverse"; ValueType: string; ValueName: ""; ValueData: "Play with Syncverse"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\video\shell\Syncverse"; ValueType: string; ValueName: "Icon"; ValueData: "{app}\{#MyAppExeName},0"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Classes\SystemFileAssociations\video\shell\Syncverse\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#MyAppExeName}"" ""%1"""; Flags: uninsdeletekey

[Run]
; Remove any stale Syncverse firewall rule before adding the current rule (idempotent upgrades)
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Syncverse Watch Party"""; Flags: runhidden; Tasks: firewall; Check: IsAdminInstallMode
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall add rule name=""Syncverse Watch Party"" dir=in action=allow program=""{app}\{#MyAppExeName}"" protocol=UDP"; StatusMsg: "Configuring Windows Firewall rule for Syncverse Watch Party..."; Flags: runhidden; Tasks: firewall; Check: IsAdminInstallMode
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#StringChange(MyAppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{sys}\netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Syncverse Watch Party"" program=""{app}\{#MyAppExeName}"""; Flags: runhidden; RunOnceId: "RemoveSyncverseFirewallRule"; Check: IsAdminInstallMode

[Code]
const
  SHCNE_ASSOCCHANGED = $08000000;
  SHCNF_IDLIST       = $00000000;

procedure SHChangeNotify(wEventId: Integer; uFlags: Cardinal; dwItem1, dwItem2: LongInt);
  external 'SHChangeNotify@shell32.dll stdcall';

// Notify Windows Shell of file association changes
procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    // Refreshes Windows Explorer icon cache and file associations
    SHChangeNotify(SHCNE_ASSOCCHANGED, SHCNF_IDLIST, 0, 0);
  end;
end;
