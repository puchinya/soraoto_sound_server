#ifndef MyAppVersion
  #define MyAppVersion "0.2.3"
#endif
#ifndef SourceDir
  #define SourceDir "..\..\target\release\SoraotoSoundServer"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\target\release"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "SoraotoSoundServer-windows-x64-setup"
#endif
#ifndef AppIconFile
  #define AppIconFile "..\..\crates\tray\assets\AppIcon.ico"
#endif
#ifndef LicenseFile
  #define LicenseFile "..\..\LICENSE"
#endif

[Setup]
AppId={{8E9E6E74-4D7E-4D62-9D6A-6B64E27A4E10}
AppName=SoraotoSoundServer
AppVersion={#MyAppVersion}
AppVerName=SoraotoSoundServer {#MyAppVersion}
AppPublisher=puchinya
AppPublisherURL=https://github.com/puchinya/soraoto_sound_server
AppSupportURL=https://github.com/puchinya/soraoto_sound_server/issues
AppUpdatesURL=https://github.com/puchinya/soraoto_sound_server/releases
DefaultDirName={localappdata}\Programs\SoraotoSoundServer
DefaultGroupName=SoraotoSoundServer
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
SetupIconFile={#AppIconFile}
UninstallDisplayIcon={app}\SoraotoSoundServer.exe
UninstallDisplayName=SoraotoSoundServer
LicenseFile={#LicenseFile}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "japanese"; MessagesFile: "compiler:Languages\Japanese.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
japanese.InstallingRuntime=Windows App Runtime 1.8 (x64) をインストールしています...
english.InstallingRuntime=Installing Windows App Runtime 1.8 (x64)...
japanese.DownloadingRuntime=Windows App Runtime 1.8 (x64) をダウンロードしています...
english.DownloadingRuntime=Downloading Windows App Runtime 1.8 (x64)...
japanese.DesktopIcon=デスクトップにショートカットを作成する
english.DesktopIcon=Create a desktop shortcut

[Tasks]
Name: "desktopicon"; Description: "{cm:DesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked

[InstallDelete]
; Versions up to 0.2.2 came with it.
Type: files; Name: "{app}\soraoto-sound-server.exe"

[Files]
Source: "{#SourceDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\SoraotoSoundServer"; Filename: "{app}\SoraotoSoundServer.exe"
Name: "{autodesktop}\SoraotoSoundServer"; Filename: "{app}\SoraotoSoundServer.exe"; Tasks: desktopicon

[Run]
Filename: "{tmp}\WindowsAppRuntimeInstall-x64.exe"; Parameters: "--quiet"; StatusMsg: "{cm:InstallingRuntime}"; Flags: shellexec waituntilterminated; Check: ShouldInstallRuntime
Filename: "{app}\SoraotoSoundServer.exe"; Description: "{cm:LaunchProgram,SoraotoSoundServer}"; Flags: nowait postinstall skipifsilent

[Code]
var
  DownloadPage: TDownloadWizardPage;
  RuntimeDownloaded: Boolean;

function HasRuntimePackageInKey(RootKey: Integer; SubKey: String): Boolean;
var
  Names: TArrayOfString;
  I: Integer;
  LowerName: String;
begin
  Result := False;
  if RegGetSubkeyNames(RootKey, SubKey, Names) then begin
    for I := 0 to GetArrayLength(Names) - 1 do begin
      LowerName := Lowercase(Names[I]);
      if (Pos('microsoft.windowsappruntime.1.8_', LowerName) = 1) and
         (Pos('_x64__', LowerName) > 0) then begin
        Result := True;
        Exit;
      end;
    end;
  end;
end;

function IsWindowsAppRuntime18X64Installed(): Boolean;
var
  MachineRoot: Integer;
begin
  Result := HasRuntimePackageInKey(
    HKEY_CURRENT_USER,
    'Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages'
  );
  if not Result then begin
    if IsWin64 then
      MachineRoot := HKLM64
    else
      MachineRoot := HKLM;
    Result := HasRuntimePackageInKey(
      MachineRoot,
      'SOFTWARE\Microsoft\Windows\CurrentVersion\Appx\AppxAllUserStore\Applications'
    );
  end;
end;

function OnDownloadProgress(const Url, FileName: String; const Progress, ProgressMax: Int64): Boolean;
begin
  if Progress = ProgressMax then
    Log(Format('Successfully downloaded %s', [FileName]));
  Result := True;
end;

procedure StopRunningProcesses();
var
  ResultCode: Integer;
begin
  Exec('taskkill.exe', '/F /T /IM SoraotoSoundServer.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /T /IM soraoto-voicevox.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  Exec('taskkill.exe', '/F /T /IM soraoto-vst3.exe', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure InitializeWizard();
begin
  RuntimeDownloaded := False;
  DownloadPage := CreateDownloadPage(
    SetupMessage(msgWizardPreparing),
    ExpandConstant('{cm:DownloadingRuntime}'),
    @OnDownloadProgress
  );
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  if (CurPageID = wpReady) and (not IsWindowsAppRuntime18X64Installed()) then begin
    DownloadPage.Clear;
    DownloadPage.Add(
      'https://aka.ms/windowsappsdk/1.8/latest/windowsappruntimeinstall-x64.exe',
      'WindowsAppRuntimeInstall-x64.exe',
      ''
    );
    DownloadPage.Show;
    try
      try
        DownloadPage.Download;
        RuntimeDownloaded := True;
        Result := True;
      except
        if DownloadPage.AbortedByUser then
          Log('Windows App Runtime download aborted by user.')
        else
          SuppressibleMsgBox(AddPeriod(GetExceptionMessage), mbCriticalError, MB_OK, IDOK);
        Result := False;
      end;
    finally
      DownloadPage.Hide;
    end;
  end else
    Result := True;
end;

function ShouldInstallRuntime(): Boolean;
begin
  Result := RuntimeDownloaded and FileExists(ExpandConstant('{tmp}\WindowsAppRuntimeInstall-x64.exe'));
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  StopRunningProcesses();
  Result := '';
end;

function InitializeUninstall(): Boolean;
begin
  StopRunningProcesses();
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then begin
    RegDeleteValue(
      HKEY_CURRENT_USER,
      'Software\Microsoft\Windows\CurrentVersion\Run',
      'SoraotoSoundServer'
    );
  end;
end;
