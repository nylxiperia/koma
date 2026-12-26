#ifndef AppVersion
  #define AppVersion "0.3.0"
#endif

[Setup]
AppId={{E7D4A190-5C8B-4B29-9A63-41F8E2C0B911}
AppName=Koma
AppVersion={#AppVersion}
AppVerName=Koma {#AppVersion}
AppPublisher=Koma
DefaultDirName={localappdata}\Programs\Koma
DisableProgramGroupPage=yes
UsePreviousAppDir=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
CloseApplications=yes
RestartApplications=no
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
SetupIconFile=..\assets\koma.ico
UninstallDisplayIcon={app}\koma.exe
UninstallDisplayName=Koma
OutputDir=..\target\installer
OutputBaseFilename=Koma-Setup-{#AppVersion}

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[Files]
Source: "..\target\release\koma.exe"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Koma"; Filename: "{app}\koma.exe"; AppUserModelID: "app.koma.reader"
Name: "{autodesktop}\Koma"; Filename: "{app}\koma.exe"; Tasks: desktopicon; AppUserModelID: "app.koma.reader"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\koma.exe"; ValueType: string; ValueData: "{app}\koma.exe"; Flags: uninsdeletekey
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\koma.exe"; ValueType: string; ValueName: "Path"; ValueData: "{app}"

[Run]
Filename: "{app}\koma.exe"; Description: "{cm:LaunchProgram,Koma}"; Flags: nowait postinstall skipifsilent

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if (CurUninstallStep = usPostUninstall) and (not UninstallSilent) then
  begin
    DataDir := ExpandConstant('{localappdata}\Koma');
    if DirExists(DataDir) then
    begin
      if MsgBox(
        '是否同时删除 Koma 的本地用户数据（配置、书库记录、漫画源与下载）？' + #13#10 +
        DataDir,
        mbConfirmation,
        MB_YESNO or MB_DEFBUTTON2
      ) = IDYES then
      begin
        DelTree(DataDir, True, True, True);
      end;
    end;
  end;
end;
