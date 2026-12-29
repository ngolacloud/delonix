# install.ps1 - installs the Delonix client on Windows.
#
#   irm https://github.com/ngolacloud/delonix/releases/latest/download/install.ps1 | iex
#
# With options, the same script as a block:
#
#   & ([scriptblock]::Create((irm https://github.com/ngolacloud/delonix/releases/latest/download/install.ps1))) -Version v0.3.0
#
#   -Version vX.Y.Z   a specific release instead of the latest
#   -Uninstall        removes the client and its PATH entry; guests are kept
#
# It needs no administrator. It installs ONE file, delonix.exe, in
# %LOCALAPPDATA%\Programs\delonix, and adds that directory to the user's PATH. The
# engine itself runs in a WSL2 distribution that `delonix machine init` creates.
#
# FAIL CLOSED: SHA256SUMS must carry a valid minisign signature of the release key
# below, and the client must match SHA256SUMS. There is no switch to skip either.
#
# Everything is inside a function called on the last line, so a download cut half
# way does not parse and nothing runs. It throws and never calls `exit`, which
# under `iex` would close the user's own window. ASCII only: Windows PowerShell 5.1
# reads a file without a BOM in the machine's code page.
param(
    [string]$Version = 'latest',
    [switch]$Uninstall
)

function Install-DelonixClient {
    param([string]$Version, [bool]$Uninstall)

    $ErrorActionPreference = 'Stop'
    # The progress bar of Windows PowerShell 5.1 makes a download many times slower.
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'https://github.com/ngolacloud/delonix'
    # The same key as MINISIGN_PUBKEY in install.sh; scripts/test_client_installers.py
    # fails when the two differ.
    $publicKey = 'RWSiOqlKAnVVB+pJLQxgYHq/kdN6RbBQdlL5gOcZ6H/xkwSAPIqTo+GB'
    # Windows has no minisign. The official build, pinned by digest.
    $minisignUrl = 'https://github.com/jedisct1/minisign/releases/download/0.12/minisign-0.12-win64.zip'
    $minisignSha = '37b600344e20c19314b2e82813db2bfdcc408b77b876f7727889dbd46d539479'

    $binDir = Join-Path $env:LOCALAPPDATA 'Programs\delonix'
    $exe = Join-Path $binDir 'delonix.exe'

    # Reads and writes the user's PATH without expanding %VARIABLES% other programs
    # put there: [Environment]::SetEnvironmentVariable would freeze them.
    function Update-UserPath([bool]$Add) {
        $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
        try {
            $old = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
            $parts = @($old -split ';' | Where-Object { $_ -ne '' -and $_.TrimEnd('\') -ne $binDir })
            if ($Add) { $parts += $binDir }
            $new = $parts -join ';'
            if ($new -ne $old) {
                $key.SetValue('Path', $new, [Microsoft.Win32.RegistryValueKind]::ExpandString)
                # Only this call tells running programs that the environment changed.
                [Environment]::SetEnvironmentVariable('DELONIX_PATH_CHANGED', '1', 'User')
                [Environment]::SetEnvironmentVariable('DELONIX_PATH_CHANGED', $null, 'User')
            }
        } finally { $key.Close() }
    }

    if ($Uninstall) {
        if (-not (Test-Path -LiteralPath $exe)) { throw "delonix: no client in $binDir" }
        Remove-Item -LiteralPath $exe -Force
        Remove-Item -Path (Join-Path $binDir 'delonix.exe.old*') -Force -ErrorAction SilentlyContinue
        if (-not (Get-ChildItem -LiteralPath $binDir -Force)) { Remove-Item -LiteralPath $binDir }
        Update-UserPath $false
        Write-Host "Removed $exe. Guests were kept: 'wsl --list' shows them as delonix-<name>."
        return
    }

    # The machine's own architecture. $env:PROCESSOR_ARCHITECTURE describes the
    # PROCESS, and an x64 PowerShell on an ARM Windows answers AMD64.
    $arch = (Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Session Manager\Environment').PROCESSOR_ARCHITECTURE
    switch ($arch) {
        'AMD64' { $asset = 'delonix-x86_64-windows.exe'; $minisignDir = 'x86_64' }
        'ARM64' { $asset = 'delonix-aarch64-windows.exe'; $minisignDir = 'aarch64' }
        default { throw "delonix: there is no Windows client for $arch (only x86-64 and ARM64)" }
    }
    if ($Version -eq 'latest') { $base = "$repo/releases/latest/download" }
    else { $base = "$repo/releases/download/$Version" }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ('delonix-' + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        function Get-File([string]$Url, [string]$Name, [string]$Failure) {
            $out = Join-Path $tmp $Name
            try { Invoke-WebRequest -UseBasicParsing -Uri $Url -OutFile $out }
            catch { throw "delonix: $Failure ($Url): $($_.Exception.Message)" }
            return $out
        }

        Write-Host "Downloading the Delonix client ($Version, $arch)..."
        $sums = Get-File "$base/SHA256SUMS" 'SHA256SUMS' 'could not download SHA256SUMS'
        Get-File "$base/SHA256SUMS.minisig" 'SHA256SUMS.minisig' 'this release has no signature, nothing was installed' | Out-Null

        $zip = Get-File $minisignUrl 'minisign.zip' 'could not download minisign, needed to verify the signature'
        if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne $minisignSha) {
            throw 'delonix: the minisign download does not match its pinned SHA-256, nothing was installed'
        }
        Expand-Archive -LiteralPath $zip -DestinationPath (Join-Path $tmp 'minisign')
        $minisign = Join-Path $tmp "minisign\minisign-win64\$minisignDir\minisign.exe"
        & $minisign -V -q -P $publicKey -m $sums | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "delonix: SIGNATURE verification FAILED: this release was NOT signed by the Delonix key. Nothing was installed. Report it at $repo/security"
        }
        Write-Host 'Signature verified.'

        $want = $null
        foreach ($line in Get-Content -LiteralPath $sums) {
            $f = $line -split '\s+', 2
            if ($f.Count -eq 2 -and $f[1] -eq $asset) { $want = $f[0] }
        }
        if (-not $want) { throw "delonix: release $Version has no client for Windows $arch (the first one that has it is v0.3.0)" }
        $new = Get-File "$base/$asset" 'delonix.exe' "could not download $asset"
        if ((Get-FileHash -LiteralPath $new -Algorithm SHA256).Hash -ne $want) {
            throw "delonix: SHA256 verification FAILED for ${asset}: corrupted or tampered download, nothing was installed"
        }
        $reported = & $new --version
        if ($LASTEXITCODE -ne 0) { throw 'delonix: the downloaded client does not start on this Windows, nothing was installed' }

        New-Item -ItemType Directory -Path $binDir -Force | Out-Null
        Remove-Item -Path (Join-Path $binDir 'delonix.exe.old*') -Force -ErrorAction SilentlyContinue
        Copy-Item -LiteralPath $new -Destination "$exe.new" -Force
        if (Test-Path -LiteralPath $exe) {
            # Windows refuses to overwrite a program that is running and allows
            # renaming it; the next install removes the old one.
            Move-Item -LiteralPath $exe -Destination ($exe + '.old-' + [Guid]::NewGuid().ToString('N'))
        }
        Move-Item -LiteralPath "$exe.new" -Destination $exe
        Remove-Item -Path (Join-Path $binDir 'delonix.exe.old*') -Force -ErrorAction SilentlyContinue
        Update-UserPath $true
        if (-not (($env:Path -split ';') -contains $binDir)) { $env:Path = "$env:Path;$binDir" }

        Write-Host "Installed $(@($reported)[0]) in $exe"
        Write-Host 'Next: delonix machine doctor, then delonix machine init'
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

Install-DelonixClient -Version $Version -Uninstall $Uninstall.IsPresent
