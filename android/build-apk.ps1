$ErrorActionPreference = "Stop"

$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $scriptDir

$sdk = if ($env:ANDROID_HOME) { $env:ANDROID_HOME } else { Join-Path $env:LOCALAPPDATA "Android\Sdk" }
$buildTools = Join-Path $sdk "build-tools\35.0.0"
$platformJar = Join-Path $sdk "platforms\android-35\android.jar"

$aapt2 = Join-Path $buildTools "aapt2.exe"
$d8Jar = Join-Path $buildTools "lib\d8.jar"
$zipalign = Join-Path $buildTools "zipalign.exe"
$apksignerJar = Join-Path $buildTools "lib\apksigner.jar"

$buildDir = Join-Path $scriptDir "build"
$genDir = Join-Path $buildDir "gen"
$classesDir = Join-Path $buildDir "classes"
$dexDir = Join-Path $buildDir "dex"

if (Test-Path $buildDir) {
    Remove-Item -Recurse -Force $buildDir
}
New-Item -ItemType Directory -Force -Path $genDir, $classesDir, $dexDir | Out-Null

Write-Host "[1/7] Compiling resources..."
& $aapt2 compile --dir "res" -o "$buildDir\res.zip"
if ($LASTEXITCODE -ne 0) { throw "aapt2 compile failed ($LASTEXITCODE)" }

Write-Host "[2/7] Linking resources..."
& $aapt2 link `
    -o "$buildDir\unsigned.apk" `
    -I $platformJar `
    --manifest "AndroidManifest.xml" `
    --java $genDir `
    --min-sdk-version 26 `
    --target-sdk-version 35 `
    "$buildDir\res.zip"
if ($LASTEXITCODE -ne 0) { throw "aapt2 link failed ($LASTEXITCODE)" }

Write-Host "[3/7] Compiling Java sources..."
$javaFiles = @(Get-ChildItem -Recurse -Filter "*.java" -Path "src", $genDir | ForEach-Object { $_.FullName })
& javac -source 11 -target 11 -encoding UTF-8 -cp $platformJar -d $classesDir $javaFiles
if ($LASTEXITCODE -ne 0) { throw "javac failed ($LASTEXITCODE)" }

Write-Host "[4/7] Packaging classes..."
& jar cf "$buildDir\classes.jar" -C $classesDir .
if ($LASTEXITCODE -ne 0) { throw "jar cf failed ($LASTEXITCODE)" }

Write-Host "[5/7] Converting bytecode to DEX..."
& java -Xmx1024M -cp $d8Jar com.android.tools.r8.D8 --min-api 26 --lib $platformJar --output $dexDir "$buildDir\classes.jar"
if ($LASTEXITCODE -ne 0) { throw "d8 failed ($LASTEXITCODE)" }

Write-Host "[6/7] Adding classes.dex and aligning APK..."
& jar uf "$buildDir\unsigned.apk" -C $dexDir classes.dex
if ($LASTEXITCODE -ne 0) { throw "jar uf failed ($LASTEXITCODE)" }

& $zipalign -f -p 4 "$buildDir\unsigned.apk" "$buildDir\aligned.apk"
if ($LASTEXITCODE -ne 0) { throw "zipalign failed ($LASTEXITCODE)" }

Write-Host "[7/7] Signing and verifying APK..."
$keystore = Join-Path $scriptDir "debug.keystore"
if (-not (Test-Path $keystore)) {
    & keytool -genkeypair -v `
        -keystore $keystore `
        -storepass android `
        -alias androiddebugkey `
        -keypass android `
        -keyalg RSA `
        -keysize 2048 `
        -validity 10000 `
        -dname "CN=PhoneMic,O=Local,C=EG"
    if ($LASTEXITCODE -ne 0) { throw "keytool failed ($LASTEXITCODE)" }
}

$outApk = Join-Path $scriptDir "phone-mic.apk"
& java -jar $apksignerJar sign `
    --ks $keystore `
    --ks-pass pass:android `
    --key-pass pass:android `
    --out $outApk `
    "$buildDir\aligned.apk"
if ($LASTEXITCODE -ne 0) { throw "apksigner sign failed ($LASTEXITCODE)" }

& java -jar $apksignerJar verify $outApk
if ($LASTEXITCODE -ne 0) { throw "apksigner verify failed ($LASTEXITCODE)" }

$sizeKb = [Math]::Round((Get-Item $outApk).Length / 1KB, 1)
Write-Host "Built: $outApk ($sizeKb KB)"
