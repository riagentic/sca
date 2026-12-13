# Install the latest sca release for this user, on Windows:
#   irm https://raw.githubusercontent.com/riagentic/sca/main/install.ps1 | iex
# $env:SCA_VERSION = 'v1.0.0' picks a release, $env:SCA_DIR another folder.
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'riagentic/sca'
    $dir = if ($env:SCA_DIR) { $env:SCA_DIR } else { Join-Path $env:LOCALAPPDATA 'Programs\sca' }
    $version = if ($env:SCA_VERSION) { $env:SCA_VERSION } else {
        (Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest").tag_name
    }
    # Windows on ARM runs the x86_64 binary.
    $name = "sca-$version-x86_64-pc-windows-msvc"
    $from = "https://github.com/$repo/releases/download/$version"

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Invoke-WebRequest -UseBasicParsing "$from/SHA256SUMS" -OutFile "$tmp\SHA256SUMS"
        Invoke-WebRequest -UseBasicParsing "$from/$name.zip" -OutFile "$tmp\sca.zip"
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match "[ *]$([regex]::Escape($name)).zip$" }
        $got = (Get-FileHash "$tmp\sca.zip" -Algorithm SHA256).Hash
        if (-not $line -or $got -ne ($line -split ' ')[0]) { throw "sca: checksum mismatch for $name.zip" }
        Expand-Archive "$tmp\sca.zip" $tmp
        New-Item -ItemType Directory -Force $dir | Out-Null
        Copy-Item -Force "$tmp\$name\sca.exe" "$dir\sca.exe"
    } finally {
        Remove-Item -Recurse -Force $tmp
    }
    Write-Host "installed $(& "$dir\sca.exe" -V) in $dir"

    # The raw value keeps entries like %USERPROFILE%\bin as they are.
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
    $path = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
    if (($path -split ';') -notcontains $dir) {
        $key.SetValue('Path', (@($path.TrimEnd(';'), $dir) | Where-Object { $_ }) -join ';', 'ExpandString')
        # Setting any variable this way tells running programs to reload PATH.
        [Environment]::SetEnvironmentVariable('SCA_INSTALL', '1', 'User')
        [Environment]::SetEnvironmentVariable('SCA_INSTALL', $null, 'User')
    }
    $key.Close()
    if (($env:Path -split ';') -notcontains $dir) { $env:Path += ";$dir" }
}
