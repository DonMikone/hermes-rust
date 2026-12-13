# Install hermes-rs from a GitHub release on Windows.
#
#   irm https://raw.githubusercontent.com/donmikone/hermes-rust/main/scripts/install.ps1 | iex
#
# Environment:
#   HERMES_RS_VERSION         release tag to install, e.g. v0.1.0 (default: latest)
#   HERMES_RS_INSTALL_DIR     target directory (default: %LOCALAPPDATA%\hermes-rs\bin)
#   HERMES_RS_DOWNLOAD_URL    base URL of the release assets (default: GitHub)
#   HERMES_RS_NO_MODIFY_PATH  set to 1 to leave the user PATH alone
#
# The archive is verified against the release's checksums.txt before
# anything is installed. Errors throw instead of calling exit, so a failed
# install never closes the shell that ran `iex`.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'donmikone/hermes-rust'
    $installDir = $env:HERMES_RS_INSTALL_DIR
    if (-not $installDir) { $installDir = Join-Path $env:LOCALAPPDATA 'hermes-rs\bin' }
    $downloadUrl = $env:HERMES_RS_DOWNLOAD_URL
    if (-not $downloadUrl) { $downloadUrl = "https://github.com/$repo/releases/download" }

    function Say([string]$msg) { Write-Host "hermes-rs install: $msg" }

    $cpu = $env:PROCESSOR_ARCHITEW6432
    if (-not $cpu) { $cpu = $env:PROCESSOR_ARCHITECTURE }
    switch ($cpu) {
        'AMD64' { $arch = 'amd64' }
        'ARM64' { $arch = 'arm64' }
        'x86' { $arch = '386' }
        default { throw "hermes-rs install: unsupported architecture: $cpu" }
    }

    $version = $env:HERMES_RS_VERSION
    if (-not $version) {
        $latest = Invoke-RestMethod -UseBasicParsing "https://api.github.com/repos/$repo/releases/latest"
        $version = $latest.tag_name
        if (-not $version) { throw 'hermes-rs install: could not find the latest release; set HERMES_RS_VERSION' }
    }
    if (-not $version.StartsWith('v')) { $version = "v$version" }

    $archive = "hermes-rs_$($version.Substring(1))_windows_$arch.zip"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("hermes-rs-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Say "downloading $archive ($version)"
        $zip = Join-Path $tmp $archive
        $sums = Join-Path $tmp 'checksums.txt'
        try {
            Invoke-WebRequest -UseBasicParsing "$downloadUrl/$version/$archive" -OutFile $zip
            Invoke-WebRequest -UseBasicParsing "$downloadUrl/$version/checksums.txt" -OutFile $sums
        } catch {
            throw "hermes-rs install: download failed: $downloadUrl/$version/$archive ($($_.Exception.Message))"
        }

        $want = $null
        foreach ($line in Get-Content $sums) {
            $parts = $line -split '\s+'
            if ($parts.Count -ge 2 -and $parts[1].TrimStart('*') -eq $archive) { $want = $parts[0].ToLowerInvariant() }
        }
        if (-not $want) { throw "hermes-rs install: $archive is not listed in checksums.txt" }
        $got = (Get-FileHash -Algorithm SHA256 $zip).Hash.ToLowerInvariant()
        if ($got -ne $want) {
            throw "hermes-rs install: checksum mismatch for $archive (want $want, got $got); nothing was installed"
        }

        $unpacked = Join-Path $tmp 'unpacked'
        Expand-Archive -Path $zip -DestinationPath $unpacked
        $exe = Join-Path $unpacked 'hermes-rs.exe'
        if (-not (Test-Path $exe)) { throw 'hermes-rs install: archive has no hermes-rs.exe' }

        New-Item -ItemType Directory -Force -Path $installDir | Out-Null
        $target = Join-Path $installDir 'hermes-rs.exe'
        Copy-Item -Force $exe $target
        Say "installed $(& $target --version) to $target"
    } finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    # Read and write the raw registry value, so %VAR% entries in the user
    # PATH stay unexpanded. HERMES_RS_ENV_KEY (a key under HKCU) exists for
    # tests; it defaults to the real Environment key.
    $envKey = $env:HERMES_RS_ENV_KEY
    if (-not $envKey) { $envKey = 'Environment' }
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($envKey)
    try {
        $userPath = [string]$key.GetValue('Path', '', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        $entries = $userPath -split ';' | ForEach-Object { $_.TrimEnd('\') }
        if ($entries -contains $installDir.TrimEnd('\')) {
            # Already there.
        } elseif ($env:HERMES_RS_NO_MODIFY_PATH -eq '1') {
            Say "$installDir is not on your PATH; add it to use hermes-rs from any shell"
        } else {
            $newPath = if ($userPath) { "$($userPath.TrimEnd(';'));$installDir" } else { $installDir }
            $key.SetValue('Path', $newPath, [Microsoft.Win32.RegistryValueKind]::ExpandString)
            if ($envKey -eq 'Environment') {
                # Setting and clearing a variable broadcasts WM_SETTINGCHANGE,
                # so new terminals see the PATH without a sign-out.
                [Environment]::SetEnvironmentVariable('HERMES_RS_INSTALL', '1', 'User')
                [Environment]::SetEnvironmentVariable('HERMES_RS_INSTALL', $null, 'User')
            }
            $env:Path = "$env:Path;$installDir"
            Say "added $installDir to your user PATH; open a new terminal to pick it up"
        }
    } finally {
        $key.Close()
    }
    Say 'next: run: hermes-rs setup'
}
