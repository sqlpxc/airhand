param(
    [Parameter(Mandatory=$true)][string]$Source,
    [Parameter(Mandatory=$true)][string]$ReferenceApk,
    [Parameter(Mandatory=$true)][string]$Keystore,
    [string]$KeyAlias = 'wheelpatch',
    [string]$GradleInit = ''
)
$ErrorActionPreference = 'Stop'
$sourcePath = (Resolve-Path -LiteralPath $Source).Path
if ($sourcePath -match '[^\x00-\x7F]') { throw 'Use an ASCII source directory.' }
if (-not $env:AIRHAND_KEYSTORE_PASSWORD) { throw 'Set AIRHAND_KEYSTORE_PASSWORD to the password of your own signing key.' }
if (-not $env:AIRHAND_SERVER -or -not $env:AIRHAND_SERVER_FP) { throw 'Set AIRHAND_SERVER and AIRHAND_SERVER_FP for your relay before building.' }
& node (Join-Path $PSScriptRoot 'apply.mjs') $sourcePath
if ($LASTEXITCODE -ne 0) { throw 'Source verification failed.' }
& git -C $sourcePath diff --quiet HEAD -- android/native crates Cargo.toml Cargo.lock
if ($LASTEXITCODE -ne 0) { throw 'Native source changed; compile Rust instead of reusing the official APK.' }
$referencePath = (Resolve-Path -LiteralPath $ReferenceApk).Path
if ((Get-FileHash -LiteralPath $referencePath -Algorithm SHA256).Hash.ToLowerInvariant() -ne 'ece78a803787a64c6b1231b0657a29f9590bec2364d47b58ed0e491d2f1d1010') {
    throw 'Reference must be the verified official v0.4.1 Android APK.'
}
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [IO.Compression.ZipFile]::OpenRead($referencePath)
try {
    foreach ($abi in @('arm64-v8a','armeabi-v7a','x86_64')) {
        $entry = $archive.GetEntry("lib/$abi/libairhand_android.so")
        if ($null -eq $entry) { throw "Missing native library: $abi" }
        $dir = Join-Path $sourcePath "android/app/build/rustJniLibs/$abi"
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        [IO.Compression.ZipFileExtensions]::ExtractToFile($entry,(Join-Path $dir 'libairhand_android.so'),$true)
    }
} finally { $archive.Dispose() }
$argsForGradle = @(':app:testReleaseUnitTest',':app:lintRelease',':app:assembleRelease','-x',':app:cargoBuild','--console=plain',
    "-Pairhand.keystore=$((Resolve-Path -LiteralPath $Keystore).Path)",
    "-Pairhand.keystorePassword=$env:AIRHAND_KEYSTORE_PASSWORD", "-Pairhand.keyAlias=$KeyAlias", "-Pairhand.keyPassword=$env:AIRHAND_KEYSTORE_PASSWORD")
if ($GradleInit) { $argsForGradle += @('--init-script',(Resolve-Path -LiteralPath $GradleInit).Path) }
Push-Location (Join-Path $sourcePath 'android')
try {
    & .\gradlew.bat @argsForGradle
    if ($LASTEXITCODE -ne 0) { throw 'Android build/check failed.' }
} finally { Pop-Location }
$apkDir = Join-Path $sourcePath 'android/app/build/outputs/apk/release'
$metadata = Get-Content -LiteralPath (Join-Path $apkDir 'output-metadata.json') -Raw | ConvertFrom-Json
foreach ($element in $metadata.elements) { Write-Host "APK: $(Join-Path $apkDir $element.outputFile)" }
