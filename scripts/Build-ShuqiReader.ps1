# Run with Windows PowerShell or PowerShell 7 in the local project.
$ErrorActionPreference='Stop'
$folder=Join-Path (Split-Path $PSScriptRoot) 'renderer'
$core=Join-Path $folder 'Microsoft.Web.WebView2.Core.dll'
$forms=Join-Path $folder 'Microsoft.Web.WebView2.WinForms.dll'
foreach($file in @($core,$forms,(Join-Path $folder 'WebView2Loader.dll'))){
    $signed=Get-AuthenticodeSignature -LiteralPath $file
    if($signed.Status -ne 'Valid' -or $signed.SignerCertificate.Subject -notmatch 'CN=Microsoft Corporation,'){
        throw "Invalid Microsoft signature: $file"
    }
}
$dest=Join-Path $folder 'ShuqiReader.exe'
& "$env:SystemRoot\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:exe /codepage:65001 /optimize+ /platform:x64 "/out:$dest" "/r:$core" "/r:$forms" /r:System.Web.Extensions.dll /r:System.Windows.Forms.dll /r:System.Drawing.dll (Join-Path $PSScriptRoot 'ShuqiReader.cs')
if($LASTEXITCODE -ne 0){throw 'Cannot compile ShuqiReader'}
Write-Output $dest
