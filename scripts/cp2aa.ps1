<#
  Windows helper equivalent of the Makefile (no `make` needed). Requires Docker Desktop + OpenSSH.
  Usage:
    ./scripts/cp2aa.ps1 check
    ./scripts/cp2aa.ps1 test
    ./scripts/cp2aa.ps1 build-daemon
    ./scripts/cp2aa.ps1 build-companion
    ./scripts/cp2aa.ps1 fetch-aa-cert            # Download & verify AA TLS cert while online
    ./scripts/cp2aa.ps1 setup-aa-cert            # Upload AA TLS cert to board (192.168.50.1)
    ./scripts/cp2aa.ps1 deploy-ota               # Build & push daemon (+ AA cert if fetched)
    ./scripts/cp2aa.ps1 car-test                 # Push prebuilt daemon (+ AA cert) & enable test
    ./scripts/cp2aa.ps1 logs
#>
param(
    [Parameter(Position = 0)][ValidateSet('cross-image', 'check', 'test', 'lint', 'build-daemon', 'build-companion', 'fetch-aa-cert', 'setup-aa-cert', 'deploy-ota', 'car-test', 'export-logs', 'ssh', 'logs')]
    [string]$Target = 'check',
    [string]$BoardIp = '192.168.50.1',
    [string]$BoardUser = 'root'
)
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$CrossImage = 'opi-cp2aa-cross:latest'
$AndroidImage = 'opi-cp2aa-android:latest'
$Rust = 'aarch64-unknown-linux-gnu'
$SshOpts = @('-o', 'IPQoS=0x00', '-o', 'ConnectTimeout=5', '-o', 'StrictHostKeyChecking=accept-new')
$CertDir = Join-Path $Root 'dist/aa-cert'
$AasdkBase = 'https://raw.githubusercontent.com/opencardev/aasdk/9bf6adf933665dee26532201719fac14a047ccf1/cert'
$ExpectedCrtSha = '85B5043A09B1BA9464F745E6917BDBAA2BC582FE48CB727A7787C1A832A773E4'
$ExpectedKeySha = '9E837A172A1EEF5B05CDA9DF9D086753639648A17F76C2C939BCBD094AA972F2'

function Invoke-Cross([string]$Cmd) {
    docker run --rm -t -v "${Root}:/work" -w /work `
        -v opi-cp2aa-cargo-registry:/usr/local/cargo/registry `
        -v opi-cp2aa-target:/work/target $CrossImage sh -c $Cmd
    if ($LASTEXITCODE -ne 0) { throw "failed: $Cmd" }
}
function Build-CrossImage { docker build -t $CrossImage -f "$Root/docker/Dockerfile.cross" "$Root/docker"; if ($LASTEXITCODE) { throw 'docker build failed' } }
function Build-Daemon {
    Build-CrossImage
    Invoke-Cross "cargo zigbuild --release --target $Rust.2.36 -p cp2aa-daemon && mkdir -p dist && cp target/$Rust/release/cp2aa-daemon target/$Rust/release/cp2aa-ctl dist/"
}
function Build-Companion {
    docker build -t $AndroidImage -f "$Root/docker/Dockerfile.android" "$Root/docker"
    if ($LASTEXITCODE) { throw 'android docker build failed' }
    $gradleCmd = @'
set -e
mkdir -p /work/dist
if [ -f release.keystore ]; then
    gradle --no-daemon testReleaseUnitTest assembleRelease && cp app/build/outputs/apk/release/app-release.apk /work/dist/cp2aa-companion.apk
else
    gradle --no-daemon testDebugUnitTest assembleDebug && cp app/build/outputs/apk/debug/app-debug.apk /work/dist/cp2aa-companion.apk
fi
'@ -replace "`r", ''
    docker run --rm -t -v "${Root}:/work" -w /work/android-companion `
        -v opi-cp2aa-gradle-cache:/root/.gradle $AndroidImage bash -c $gradleCmd
    if ($LASTEXITCODE -ne 0) { throw 'android companion build failed' }
}
function Fetch-AaCert {
    New-Item -ItemType Directory -Force $CertDir | Out-Null
    $crt = Join-Path $CertDir 'headunit.crt'
    $key = Join-Path $CertDir 'headunit.key'
    if (!(Test-Path $crt) -or !(Test-Path $key)) {
        Write-Host "Downloading headunit.crt + headunit.key from opencardev/aasdk..."
        Invoke-WebRequest -UseBasicParsing -Uri "$AasdkBase/headunit.crt" -OutFile $crt
        Invoke-WebRequest -UseBasicParsing -Uri "$AasdkBase/headunit.key" -OutFile $key
    }
    $gotCrt = (Get-FileHash -Algorithm SHA256 $crt).Hash.ToUpper()
    $gotKey = (Get-FileHash -Algorithm SHA256 $key).Hash.ToUpper()
    if ($gotCrt -ne $ExpectedCrtSha) {
        Remove-Item -Force $crt -ErrorAction SilentlyContinue
        throw "headunit.crt SHA-256 mismatch: got $gotCrt"
    }
    if ($gotKey -ne $ExpectedKeySha) {
        Remove-Item -Force $key -ErrorAction SilentlyContinue
        throw "headunit.key SHA-256 mismatch: got $gotKey"
    }
    Write-Host "AA Head-Unit TLS certificate verified (SHA-256 OK) in $CertDir"
}
function Push-AaCertIfPresent([string]$Dst) {
    $crt = Join-Path $CertDir 'headunit.crt'
    $key = Join-Path $CertDir 'headunit.key'
    if ((Test-Path $crt) -and (Test-Path $key)) {
        Write-Host "Installing AA TLS certificate to ${Dst}:/data/aa/ ..."
        ssh @SshOpts $Dst 'mkdir -p /data/aa && chmod 700 /data/aa'
        scp @SshOpts $crt $key "${Dst}:/data/aa/"
        ssh @SshOpts $Dst 'chmod 644 /data/aa/headunit.crt && chmod 600 /data/aa/headunit.key && sync'
    } else {
        Write-Warning "No local dist/aa-cert/headunit.{crt,key} yet. Run './scripts/cp2aa.ps1 fetch-aa-cert' while connected to the internet so Android Auto TLS works!"
    }
}

switch ($Target) {
    'cross-image' { Build-CrossImage }
    'check' { Build-CrossImage; Invoke-Cross 'cargo check --workspace --all-targets' }
    'test' { Build-CrossImage; Invoke-Cross 'cargo test --workspace' }
    'lint' { Build-CrossImage; Invoke-Cross 'cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings' }
    'build-daemon' { Build-Daemon }
    'build-companion' { Build-Companion }
    'fetch-aa-cert' { Fetch-AaCert }
    'setup-aa-cert' {
        $crt = Join-Path $CertDir 'headunit.crt'
        $key = Join-Path $CertDir 'headunit.key'
        if (!(Test-Path $crt) -or !(Test-Path $key)) { Fetch-AaCert }
        Push-AaCertIfPresent "${BoardUser}@${BoardIp}"
    }
    'deploy-ota' {
        Build-Daemon
        $dst = "${BoardUser}@${BoardIp}"
        Push-AaCertIfPresent $dst
        ssh @SshOpts $dst 'mkdir -p /data/ota/upload'
        scp @SshOpts "$Root/dist/cp2aa-daemon" "$Root/dist/cp2aa-ctl" "${dst}:/data/ota/upload/"
        ssh @SshOpts $dst 'set -e; /usr/local/sbin/cp2aa-ota-install /data/ota/upload/cp2aa-daemon /data/ota/upload/cp2aa-ctl; rm -rf /data/ota/upload; systemctl restart cp2aa-daemon; sleep 1; systemctl --no-pager -n 15 status cp2aa-daemon || true'
    }
    'ssh' { ssh @SshOpts "${BoardUser}@${BoardIp}" }
    'car-test' {
        $dst = "${BoardUser}@${BoardIp}"
        if (!(Test-Path "$Root/dist/cp2aa-daemon")) { throw 'Run build-daemon first' }
        Push-AaCertIfPresent $dst
        ssh @SshOpts $dst 'mkdir -p /data/ota/upload'
        if ($LASTEXITCODE) { throw 'Cannot reach board' }
        scp @SshOpts "$Root/dist/cp2aa-daemon" "$Root/dist/cp2aa-ctl" "$Root/scripts/car-test.sh" "${dst}:/data/ota/upload/"
        if ($LASTEXITCODE) { throw 'Upload failed' }
        ssh @SshOpts $dst 'set -e; /usr/local/sbin/cp2aa-ota-install /data/ota/upload/cp2aa-daemon /data/ota/upload/cp2aa-ctl; sh /data/ota/upload/car-test.sh start'
        if ($LASTEXITCODE) { throw 'Car test setup failed' }
    }
    'export-logs' {
        $dst = "${BoardUser}@${BoardIp}"
        scp @SshOpts "$Root/scripts/car-test.sh" "${dst}:/data/car-test.sh"
        if ($LASTEXITCODE) { throw 'Cannot reach board' }
        ssh @SshOpts $dst 'sh /data/car-test.sh export'
        if ($LASTEXITCODE) { throw 'Log export failed' }
        $LogDir = Join-Path $Root 'dist/MG3-logs'
        New-Item -ItemType Directory -Force $LogDir | Out-Null
        scp @SshOpts -r "${dst}:/boot/CP2AA-TEST" $LogDir
        if ($LASTEXITCODE) { throw 'Log download failed' }
        Write-Host "Logs saved to $LogDir"
    }
    'logs' { ssh @SshOpts "${BoardUser}@${BoardIp}" 'journalctl -fu cp2aa-daemon' }
}
