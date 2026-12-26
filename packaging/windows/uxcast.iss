; Windows installer, for Inno Setup 6.7. From the root of the repository:
;   iscc /DArch=x64 packaging\windows\uxcast.iss
; Arch: x64 or arm64. Program, Window: the executables. Licenses: folder with the license
; texts that scripts/release-files.sh creates; needed for a release.

#ifndef Arch
  #define Arch "x64"
#endif
#define Root SourcePath + "..\..\"
#ifndef Program
  #define Program "target\release\uxcast.exe"
#endif
#ifndef Window
  #define Window "target\release\uxcast-gui.exe"
#endif
#define Version ReadIni(Root + "Cargo.toml", "package", "version")
#if Version == ""
  #error No version in Cargo.toml
#endif

[Setup]
AppId={{325228D2-75C0-45C7-B6CB-DEF406CA36BF}
AppName=UxCast
AppVersion={#Version}
AppPublisher=Stefan Sichler
AppPublisherURL=https://stsichler.github.io/UxCast/
AppSupportURL=https://github.com/stsichler/UxCast/issues
VersionInfoVersion={#Version}
SourceDir={#Root}
OutputDir=target\packages
OutputBaseFilename=uxcast-{#Version}-windows-{#Arch}-setup
SetupIconFile=data\uxcast.ico
UninstallDisplayIcon={app}\uxcast.exe
DefaultDirName={autopf}\UxCast
DisableProgramGroupPage=yes
WizardStyle=modern
; Windows 11
MinVersion=10.0.22000
PrivilegesRequired=admin
#if Arch == "arm64"
ArchitecturesAllowed=arm64
ArchitecturesInstallIn64BitMode=arm64
#else
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
#endif
ChangesEnvironment=yes

[Languages]
Name: "en"; MessagesFile: "compiler:Default.isl"
Name: "de"; MessagesFile: "compiler:Languages\German.isl"
Name: "fr"; MessagesFile: "compiler:Languages\French.isl"
Name: "es"; MessagesFile: "compiler:Languages\Spanish.isl"
Name: "it"; MessagesFile: "compiler:Languages\Italian.isl"
Name: "nl"; MessagesFile: "compiler:Languages\Dutch.isl"
Name: "pl"; MessagesFile: "compiler:Languages\Polish.isl"
Name: "ptbr"; MessagesFile: "compiler:Languages\BrazilianPortuguese.isl"

[CustomMessages]
en.RuntimeTitle=Visual C++ runtime
de.RuntimeTitle=Visual-C++-Laufzeit
en.RuntimeText=UxCast needs it. Setup downloads and installs it from Microsoft.
de.RuntimeText=UxCast braucht sie. Setup lädt sie von Microsoft und installiert sie.
en.RuntimeFailed=The Visual C++ runtime from Microsoft could not be installed (%1).%n%nInstall it yourself, then start this setup again:%n%2
de.RuntimeFailed=Die Visual-C++-Laufzeit von Microsoft konnte nicht installiert werden (%1).%n%nBitte selbst installieren und dieses Setup dann neu starten:%n%2
en.Finished=UxCast is in the Start menu. Or open a new terminal and type:%n%n    uxcast cast
de.Finished=UxCast ist im Startmenü. Oder ein neues Terminal öffnen und eingeben:%n%n    uxcast cast
fr.RuntimeTitle=Bibliothèque d’exécution Visual C++
fr.RuntimeText=UxCast en a besoin. Le programme d’installation la télécharge auprès de Microsoft et l’installe.
fr.RuntimeFailed=La bibliothèque d’exécution Visual C++ de Microsoft n’a pas pu être installée (%1).%n%nInstallez-la vous-même, puis relancez ce programme d’installation :%n%2
fr.Finished=UxCast se trouve dans le menu Démarrer. Ou ouvrez un nouveau terminal et tapez :%n%n    uxcast cast
es.RuntimeTitle=Entorno de ejecución de Visual C++
es.RuntimeText=UxCast lo necesita. El instalador lo descarga de Microsoft y lo instala.
es.RuntimeFailed=No se pudo instalar el entorno de ejecución de Visual C++ de Microsoft (%1).%n%nInstálelo usted mismo y vuelva a iniciar este instalador:%n%2
es.Finished=UxCast está en el menú Inicio. O abra un terminal nuevo y escriba:%n%n    uxcast cast
it.RuntimeTitle=Runtime di Visual C++
it.RuntimeText=UxCast ne ha bisogno. Il programma di installazione lo scarica da Microsoft e lo installa.
it.RuntimeFailed=Impossibile installare il runtime di Visual C++ di Microsoft (%1).%n%nInstallarlo manualmente, poi riavviare questa installazione:%n%2
it.Finished=UxCast è nel menu Start. Oppure aprire un nuovo terminale e digitare:%n%n    uxcast cast
nl.RuntimeTitle=Visual C++-runtime
nl.RuntimeText=UxCast heeft deze nodig. Setup downloadt en installeert deze van Microsoft.
nl.RuntimeFailed=De Visual C++-runtime van Microsoft kon niet worden geïnstalleerd (%1).%n%nInstalleer deze zelf en start deze setup daarna opnieuw:%n%2
nl.Finished=UxCast staat in het Startmenu. Of open een nieuwe terminal en typ:%n%n    uxcast cast
pl.RuntimeTitle=Środowisko uruchomieniowe Visual C++
pl.RuntimeText=UxCast go potrzebuje. Instalator pobierze je od firmy Microsoft i zainstaluje.
pl.RuntimeFailed=Nie udało się zainstalować środowiska uruchomieniowego Visual C++ firmy Microsoft (%1).%n%nZainstaluj je samodzielnie, a potem uruchom ten instalator ponownie:%n%2
pl.Finished=UxCast jest w menu Start. Możesz też otworzyć nowy terminal i wpisać:%n%n    uxcast cast
ptbr.RuntimeTitle=Runtime do Visual C++
ptbr.RuntimeText=O UxCast precisa dele. O instalador o baixa da Microsoft e o instala.
ptbr.RuntimeFailed=Não foi possível instalar o runtime do Visual C++ da Microsoft (%1).%n%nInstale-o você mesmo e inicie este instalador novamente:%n%2
ptbr.Finished=O UxCast está no menu Iniciar. Ou abra um novo terminal e digite:%n%n    uxcast cast

[Files]
Source: "{#Program}"; DestDir: "{app}"; DestName: "uxcast.exe"; Flags: ignoreversion
Source: "{#Window}"; DestDir: "{app}"; DestName: "uxcast-gui.exe"; Flags: ignoreversion
Source: "README.md"; DestDir: "{app}"
Source: "LICENSE"; DestDir: "{app}"; DestName: "LICENSE.txt"
#ifdef Licenses
Source: "{#Licenses}\THIRD-PARTY-LICENSES.txt"; DestDir: "{app}"
Source: "{#Licenses}\THIRD-PARTY-LICENSES-gui.txt"; DestDir: "{app}"
Source: "{#Licenses}\COPYRIGHT-library.html"; DestDir: "{app}"
#endif

[Icons]
Name: "{autoprograms}\UxCast"; Filename: "{app}\uxcast-gui.exe"

[Run]
Filename: "{app}\uxcast-gui.exe"; Description: "{cm:LaunchProgram,UxCast}"; Flags: postinstall nowait skipifsilent runasoriginaluser

[Code]
const
  RuntimeUrl = 'https://aka.ms/vc14/vc_redist.{#Arch}.exe';
  RuntimeKey = 'SOFTWARE\Microsoft\VisualStudio\14.0\VC\Runtimes\{#Arch}';
  EnvironmentKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

var
  DownloadPage: TDownloadWizardPage;

procedure InitializeWizard;
begin
  DownloadPage := CreateDownloadPage(CustomMessage('RuntimeTitle'), CustomMessage('RuntimeText'), nil);
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpFinished then
    WizardForm.FinishedLabel.Caption := CustomMessage('Finished');
end;

function HasRuntime: Boolean;
var
  Installed: Cardinal;
begin
  Result := RegQueryDWordValue(HKLM64, RuntimeKey, 'Installed', Installed) and (Installed = 1);
end;

{ Signed by Microsoft? The file lies in a folder that only administrators can change. }
function IsFromMicrosoft(FileName: String): Boolean;
var
  Command: String;
  ExitCode: Integer;
begin
  { PowerShell 7 hands down a module path that Windows PowerShell cannot use }
  Command := '$env:PSModulePath = "$PSHOME\Modules"; ' +
    '$s = Get-AuthenticodeSignature -LiteralPath ''' + FileName + '''; ' +
    'if ($s.Status -eq ''Valid'' -and $s.SignerCertificate.Subject -match ''O=Microsoft Corporation(,|$)'') { exit 0 }; exit 1';
  StringChangeEx(Command, '"', '\"', True);
  Result := Exec(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -Command "' + Command + '"', '', SW_HIDE, ewWaitUntilTerminated, ExitCode)
    and (ExitCode = 0);
end;

{ Microsoft's runtime is not part of this setup: the GPL does not allow that. }
function InstallRuntime: String;
var
  FileName, Options: String;
  ExitCode: Integer;
begin
  Result := '';
  DownloadPage.Clear;
  DownloadPage.Add(RuntimeUrl, 'vc_redist.exe', '');
  DownloadPage.Show;
  try
    try
      DownloadPage.Download;
    except
      Result := GetExceptionMessage;
      exit;
    end;
  finally
    DownloadPage.Hide;
  end;
  FileName := ExpandConstant('{tmp}\vc_redist.exe');
  if not IsFromMicrosoft(FileName) then begin
    Result := 'signature';
    exit;
  end;
  if WizardSilent then
    Options := '/install /quiet /norestart'
  else
    Options := '/install /passive /norestart';
  if not Exec(FileName, Options, '', SW_SHOW, ewWaitUntilTerminated, ExitCode) then
    Result := SysErrorMessage(ExitCode)
  else if not HasRuntime then
    Result := 'exit code ' + IntToStr(ExitCode);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not HasRuntime then begin
    Result := InstallRuntime;
    if Result <> '' then begin
      Log('Runtime: ' + Result);
      Result := FmtMessage(CustomMessage('RuntimeFailed'), [Result, RuntimeUrl]);
    end;
  end;
end;

{ Position of our folder in Path (with a semicolon at both ends), or 0 }
function PositionInPath(Path: String): Integer;
begin
  Result := Pos(';' + Uppercase(ExpandConstant('{app}')) + ';', ';' + Uppercase(Path) + ';');
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Path: String;
begin
  if CurStep <> ssPostInstall then
    exit;
  { Never replace a Path that could not be read }
  if not RegQueryStringValue(HKLM64, EnvironmentKey, 'Path', Path) then
    Log('Path not found, left alone')
  else if PositionInPath(Path) = 0 then begin
    if (Path <> '') and (Path[Length(Path)] <> ';') then
      Path := Path + ';';
    RegWriteExpandStringValue(HKLM64, EnvironmentKey, 'Path', Path + ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Path: String;
  Position: Integer;
begin
  if (CurUninstallStep <> usUninstall) or not RegQueryStringValue(HKLM64, EnvironmentKey, 'Path', Path) then
    exit;
  Position := PositionInPath(Path);
  if Position = 0 then
    exit;
  { With the semicolon before it, or after it if it is the first one }
  if Position > 1 then
    Position := Position - 1;
  Delete(Path, Position, Length(ExpandConstant('{app}')) + 1);
  RegWriteExpandStringValue(HKLM64, EnvironmentKey, 'Path', Path);
end;
