<#
 port-driver.ps1 -- install or take away the virtual COM port driver (symbioticport.dll).
 Run by the MSI as SYSTEM with its VirtualPorts feature, which is off unless the user chooses it.

   .\port-driver.ps1 -From <folder with symbioticport.dll and symbioticport.inf>
   .\port-driver.ps1 -Uninstall      (symbiotic-ports release first: it takes the ports themselves away)

 Windows loads a driver, also a user-mode one like this, only with a signature it trusts, and we have no certificate that
 it trusts everywhere. So each computer signs its own copy: a certificate made here and now goes into the machine's
 Trusted Root and Trusted Publishers, signs the DLL and the catalog, and its private key is deleted at once, so it can
 sign nothing else. Uninstalling takes the certificate away again. The private key is never exportable and never leaves
 the machine. An upgrade with the same driver changes nothing.

 Logs to %SystemRoot%\Logs\Symbiotic\port-driver.log.
#>
param([string]$From, [switch]$Uninstall)
$ErrorActionPreference = 'Stop'

$name = 'symbioticport'
$subject = "CN=Symbiotic virtual COM port driver ($env:COMPUTERNAME)"
$subjectPrefix = 'CN=Symbiotic virtual COM port driver'
$regKey = 'HKLM:\SOFTWARE\Viper488\Symbiotic\PortDriver'

$logDir = Join-Path $env:SystemRoot 'Logs\Symbiotic'
New-Item -ItemType Directory -Force $logDir | Out-Null
$log = Join-Path $logDir 'port-driver.log'
function Log([string]$m) {
    $line = "$(Get-Date -Format 'yyyy-MM-dd HH:mm:ss') $m"
    Add-Content -Path $log -Value $line -Encoding UTF8
    Write-Host $line
}

if (-not ([Security.Principal.WindowsPrincipal] [Security.Principal.WindowsIdentity]::GetCurrent()
    ).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    throw "Administrator rights are required."
}

# pnputil's exit codes that are not failures: 3010 a restart completes it; 259 the package is in the store and no device
# took it (there is no port yet).
function Invoke-Pnputil([string[]]$argv) {
    $out = & "$env:SystemRoot\System32\pnputil.exe" @argv 2>&1 | Out-String
    $code = $LASTEXITCODE
    Log "pnputil $($argv -join ' ') -> $code"
    $out.Trim().Split("`n") | ForEach-Object { if ($_.Trim()) { Log "  $($_.TrimEnd())" } }
    if ($code -notin 0, 259, 3010) { throw "pnputil $($argv -join ' ') failed ($code)" }
}

# Our packages in the driver store (oemN.inf): by the catalog their INF names, which no language changes.
function Get-Packages {
    @(Get-ChildItem "$env:SystemRoot\INF\oem*.inf" | Where-Object { Select-String -Path $_.FullName -Pattern "^\s*CatalogFile\s*=\s*$name\.cat" -Quiet } | ForEach-Object Name)
}

function Get-Certificates([string]$store) {
    @(Get-ChildItem "Cert:\LocalMachine\$store" | Where-Object { $_.Subject -like "$subjectPrefix*" })
}

# Every package and certificate of ours but those named.
function Remove-Ours([string[]]$keepPackages = @(), [string]$keepCertificate = '') {
    foreach ($p in Get-Packages | Where-Object { $_ -notin $keepPackages }) { Invoke-Pnputil @('/delete-driver', $p, '/uninstall') }
    foreach ($store in 'Root', 'TrustedPublisher', 'My') {
        foreach ($c in Get-Certificates $store | Where-Object { $_.Thumbprint -ne $keepCertificate }) {
            Log "removing certificate $($c.Thumbprint) ($($c.Subject)) from LocalMachine\$store"
            if ($store -eq 'My') { Remove-Item $c.PSPath -DeleteKey } else { Remove-Item $c.PSPath }
        }
    }
}

# What is to be installed, before it is signed: another hash is another driver.
function Get-Hash([string]$dir) {
    (Get-FileHash -Algorithm SHA256 "$dir\$name.dll").Hash + (Get-FileHash -Algorithm SHA256 "$dir\$name.inf").Hash
}

if ($Uninstall) {
    try {
        Log 'uninstall'
        Remove-Item $regKey -Recurse -ErrorAction SilentlyContinue
        Remove-Ours
        Log 'done'
        exit 0
    } catch {
        Log "FAILED: $($_.Exception.Message)"
        exit 1
    }
}

$before = @()
$thumbprint = ''
try {
    if (-not $From) { throw '-From is required' }
    $hash = Get-Hash $From
    $had = Get-ItemProperty $regKey -ErrorAction SilentlyContinue
    $before = Get-Packages
    if ($had -and $had.Source -eq $hash -and $had.Package -in $before -and (Get-Certificates 'Root').Thumbprint -contains $had.Certificate) {
        Log "this driver is installed already ($($had.Package))"
        exit 0
    }
    Log "install from $From"

    # A folder nobody else can have prepared or can change: what is in it gets signed.
    $work = Join-Path $env:SystemRoot ("Temp\symbiotic-port-" + [Guid]::NewGuid().ToString('N'))
    $acl = New-Object Security.AccessControl.DirectorySecurity
    $acl.SetSecurityDescriptorSddlForm('O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)')
    [IO.Directory]::CreateDirectory($work, $acl) | Out-Null
    try {
        Copy-Item "$From\$name.dll", "$From\$name.inf" $work
        if ((Get-Hash $work) -ne $hash) { throw 'the driver changed while it was copied' }
        # Each signing is a version of its own, a later one the newer: Windows takes a package with the INF of one it has for
        # that one, and would keep the old DLL and the old signature.
        $now = [DateTime]::UtcNow
        $stamp = "1.0.$([int]($now - [DateTime]'2020-01-01').TotalDays).$([int][Math]::Floor($now.TimeOfDay.TotalSeconds / 2))"
        $inf = [IO.File]::ReadAllText("$work\$name.inf")
        $stamped = $inf -replace '(?m)^(\s*DriverVer\s*=\s*[\d/]+\s*,\s*)[\d.]+', "`${1}$stamp"
        if ($stamped -eq $inf) { throw 'no DriverVer in the INF' }
        [IO.File]::WriteAllText("$work\$name.inf", $stamped, [Text.Encoding]::ASCII)
        Log "driver version $stamp"
        $dll = "$work\$name.dll"; $cat = "$work\$name.cat"; $cer = "$work\signer.cer"

        $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $subject -CertStoreLocation Cert:\LocalMachine\My `
            -KeyExportPolicy NonExportable -NotAfter (Get-Date).AddYears(50)
        $thumbprint = $cert.Thumbprint
        Log "made certificate $thumbprint ($subject)"
        try {
            # Trusted first, then signed: Set-AuthenticodeSignature checks the chain as it signs. certutil, not
            # Import-Certificate: that one is refused on TrustedPublisher.
            Export-Certificate -Cert $cert -FilePath $cer | Out-Null
            foreach ($store in 'Root', 'TrustedPublisher') {
                $o = & "$env:SystemRoot\System32\certutil.exe" -f -addstore $store $cer 2>&1 | Out-String
                if ($LASTEXITCODE -ne 0) { throw "certutil -addstore $store failed ($LASTEXITCODE): $o" }
                Log "trusted in LocalMachine\$store"
            }
            # The DLL carries its own signature (the loader checks that one), and the catalog covers the signed DLL.
            $sig = Set-AuthenticodeSignature -FilePath $dll -Certificate $cert -HashAlgorithm SHA256
            if ($sig.Status -ne 'Valid') { throw "signing the DLL failed: $($sig.Status) $($sig.StatusMessage)" }
            New-FileCatalog -Path $dll, "$work\$name.inf" -CatalogFilePath $cat -CatalogVersion 2 | Out-Null
            $sig = Set-AuthenticodeSignature -FilePath $cat -Certificate $cert -HashAlgorithm SHA256
            if ($sig.Status -ne 'Valid') { throw "signing the catalog failed: $($sig.Status) $($sig.StatusMessage)" }
            Log 'signed the driver and its catalog'
        } finally {
            # The private key goes whatever happened.
            Remove-Item $cert.PSPath -DeleteKey
            if (Test-Path $cert.PSPath) { throw "the signing certificate's private key could not be deleted" }
            Log 'deleted the private key'
        }

        Invoke-Pnputil @('/add-driver', "$work\$name.inf", '/install')
        $package = Get-Packages | Where-Object { $_ -notin $before } | Select-Object -First 1
        if (-not $package) { throw 'the package is not in the driver store after pnputil /add-driver' }
        # The one before only now: ports that are there go from it to this one.
        Remove-Ours @($package) $thumbprint
        New-Item -Force $regKey | Out-Null
        Set-ItemProperty $regKey -Name Package -Value $package
        Set-ItemProperty $regKey -Name Certificate -Value $thumbprint
        Set-ItemProperty $regKey -Name Source -Value $hash
        Log "installed as $package"
    } finally {
        Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
    }
    Log 'done'
    exit 0
} catch {
    Log "FAILED: $($_.Exception.Message)"
    # Nothing half done stays behind, above all no certificate the machine trusts; a driver that was there before does.
    if ($thumbprint) {
        try {
            foreach ($p in Get-Packages | Where-Object { $_ -notin $before }) { Invoke-Pnputil @('/delete-driver', $p, '/uninstall') }
            foreach ($store in 'Root', 'TrustedPublisher', 'My') {
                foreach ($c in Get-Certificates $store | Where-Object { $_.Thumbprint -eq $thumbprint }) {
                    if ($store -eq 'My') { Remove-Item $c.PSPath -DeleteKey } else { Remove-Item $c.PSPath }
                }
            }
        } catch { Log "cleaning up failed too: $($_.Exception.Message)" }
    }
    exit 1
}
