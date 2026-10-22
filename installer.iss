; StellateMind 传统 Windows 安装向导（与 SpriteSheetTool 同样使用 Inno Setup 6 + 简体中文）
; 版本号由发版脚本注入：ISCC /DMyAppVersion=x.y.z installer.iss
#ifndef MyAppVersion
  #define MyAppVersion "1.1.25"
#endif
#define MyAppName "StellateMind"
#define MyAppPublisher "StellateMind"
#define MyAppExeName "StellateMind.exe"

[Setup]
AppId={{D4A7C1E8-52B3-4F69-9C0D-7E1A83F5B204}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={localappdata}\Programs\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
; 直接产出正式命名：StellateMind-v1.0.1.exe（上传 NAS 更新目录即可发版）
OutputDir=dist-upload
OutputBaseFilename=StellateMind-v{#MyAppVersion}
SetupIconFile=src-tauri\icons\icon.ico
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName={#MyAppName} {#MyAppVersion}
MinVersion=10.0
; 自动更新场景：安装时自动关闭正在运行的旧版本，安装完成后由 [Run] 拉起新版本
CloseApplications=yes
RestartApplications=yes

[Languages]
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"

[Files]
; Tauri 单文件应用：主程序内嵌前端与资源，无额外运行时目录
Source: "src-tauri\target\release\stellate-mind.exe"; DestDir: "{app}"; DestName: "{#MyAppExeName}"; Flags: ignoreversion
Source: "INSTALL.md"; DestDir: "{app}"; Flags: ignoreversion

[InstallDelete]
; 更新版本时移除旧版本号快捷方式，避免桌面重复
Type: files; Name: "{autodesktop}\StellateMind v*"
Type: files; Name: "{autoprograms}\StellateMind v*"

[Icons]
Name: "{autodesktop}\StellateMind v{#MyAppVersion}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"
Name: "{autoprograms}\StellateMind v{#MyAppVersion}"; Filename: "{app}\{#MyAppExeName}"; WorkingDir: "{app}"

[Run]
; 安装完成后启动软件。不加 skipifsilent：自动更新走静默安装时也能自动重启新版本
Filename: "{app}\{#MyAppExeName}"; Description: "运行 {#MyAppName}"; Flags: nowait postinstall runasoriginaluser
