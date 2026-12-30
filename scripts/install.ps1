# Installs pressreel on Windows: downloads the release, checks its SHA-256
# against the release's SHA256SUMS, puts pressreel.exe in
# %LOCALAPPDATA%\Programs\pressreel and adds that folder to your PATH.
# Nothing needs administrator rights.
#
#   irm https://github.com/petit-chat/pressreel/releases/latest/download/install.ps1 | iex
#
#   $env:PRESSREEL_VERSION = 'v0.2.0'   a given release instead of the latest
#   $env:PRESSREEL_BIN = 'C:\some\dir'  another folder for the binary
# In a script block: `irm | iex` would otherwise leave its settings and
# variables in your session (TLS 1.2, added below, is process-wide and stays
# on, which is harmless).
& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue' # Windows PowerShell 5.1 downloads far faster without it
    # Adds TLS 1.2 for Windows PowerShell 5.1, keeping what is already on (TLS 1.3).
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor 'Tls12'

    $repo = 'petit-chat/pressreel'
    $version = if ($env:PRESSREEL_VERSION -and $env:PRESSREEL_VERSION -ne 'latest') { 'v' + $env:PRESSREEL_VERSION.TrimStart('v') } else { 'latest' }
    $bin = if ($env:PRESSREEL_BIN) { $env:PRESSREEL_BIN } else { Join-Path $env:LOCALAPPDATA 'Programs\pressreel' }
    # Windows on ARM runs the x64 build.
    if ($env:PROCESSOR_ARCHITECTURE -notin 'AMD64', 'ARM64') {
        throw "pressreel has no build for $env:PROCESSOR_ARCHITECTURE Windows"
    }
    $url = if ($version -eq 'latest') { "https://github.com/$repo/releases/latest/download" } else { "https://github.com/$repo/releases/download/$version" }
    $archive = 'pressreel-x86_64-pc-windows-msvc.zip'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ([IO.Path]::GetRandomFileName())
    New-Item -ItemType Directory $tmp | Out-Null
    try {
        Write-Host "Downloading $archive ($version) ..."
        Invoke-WebRequest "$url/$archive" -OutFile "$tmp\$archive" -UseBasicParsing
        Invoke-WebRequest "$url/SHA256SUMS" -OutFile "$tmp\SHA256SUMS" -UseBasicParsing
        # A download that does not match is never installed.
        $line = Get-Content "$tmp\SHA256SUMS" | Where-Object { $_ -match " \*?$([regex]::Escape($archive))$" }
        $expected = if ($line) { ($line -split ' ')[0] } else { throw "$archive is not in SHA256SUMS" }
        $actual = (Get-FileHash "$tmp\$archive" -Algorithm SHA256).Hash.ToLower()
        if ($actual -ne $expected) { throw "$archive does not match its SHA-256: not installed" }
        Expand-Archive "$tmp\$archive" -DestinationPath $tmp
        New-Item -ItemType Directory -Force $bin | Out-Null
        # A running pressreel.exe (`start`) cannot be replaced, but it can be
        # renamed: moved aside first, removed at the next update.
        $exe = "$bin\pressreel.exe"
        Remove-Item -Force -ErrorAction SilentlyContinue "$exe.old"
        if (Test-Path $exe) { Move-Item -Force $exe "$exe.old" }
        Move-Item -Force "$tmp\pressreel.exe" $exe
    } finally {
        Remove-Item -Recurse -Force $tmp
    }

    # Note: written back as a plain string, so %VAR% entries become fixed paths.
    $path = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (($path -split ';') -notcontains $bin) {
        [Environment]::SetEnvironmentVariable('Path', "$path;$bin".TrimStart(';'), 'User')
        $env:Path += ";$bin"
        Write-Host "Added $bin to your PATH (for new terminals too)."
    }
    Write-Host "Installed $(& "$bin\pressreel.exe" version) in $bin."
    Write-Host 'Next: pressreel add <blog-url>'
}
