# Muistio installer for Windows.
#
#   irm https://raw.githubusercontent.com/muistio-dev/muistio/main/install.ps1 | iex
#
# Downloads the release binary, checks its SHA-256, puts muistio.exe in
# %LOCALAPPDATA%\Programs\muistio (or $env:MUISTIO_BIN_DIR) and adds that
# folder to your user PATH. No Rust, no compiler, no administrator rights.
# $env:MUISTIO_VERSION = 'v0.1.0' picks a release; the default is the latest.
# $env:MUISTIO_NO_PATH = '1' leaves PATH alone.

& {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

    $repo = 'muistio-dev/muistio'
    $target = 'x86_64-pc-windows-msvc'
    $binDir = $env:MUISTIO_BIN_DIR
    if (-not $binDir) { $binDir = Join-Path $env:LOCALAPPDATA 'Programs\muistio' }

    $version = $env:MUISTIO_VERSION
    if (-not $version) {
        # The redirect of /releases/latest names the tag; no API call, no rate limit.
        $resp = Invoke-WebRequest -Uri "https://github.com/$repo/releases/latest" -Method Head -UseBasicParsing
        $final = if ($resp.BaseResponse.ResponseUri) { $resp.BaseResponse.ResponseUri.AbsoluteUri } else { $resp.BaseResponse.RequestMessage.RequestUri.AbsoluteUri }
        $version = ($final -split '/')[-1]
        if ($version -notmatch '^v[0-9]') { throw "muistio install: no release found at https://github.com/$repo/releases" }
    }

    $name = "muistio-$version-$target"
    $base = "https://github.com/$repo/releases/download/$version"
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("muistio-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Write-Host "Downloading $name"
        $zip = Join-Path $tmp "$name.zip"
        try {
            Invoke-WebRequest -Uri "$base/$name.zip" -OutFile $zip -UseBasicParsing
            Invoke-WebRequest -Uri "$base/$name.zip.sha256" -OutFile "$zip.sha256" -UseBasicParsing
        }
        catch { throw "muistio install: download failed: $base/$name.zip ($($_.Exception.Message))" }

        $want = ((Get-Content "$zip.sha256" -Raw).Trim() -split '\s+')[0].ToLower()
        $got = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLower()
        if (-not $want -or $want -ne $got) { throw 'muistio install: checksum mismatch: the download is not what the release published' }

        Expand-Archive -Path $zip -DestinationPath $tmp
        New-Item -ItemType Directory -Path $binDir -Force | Out-Null
        $exe = Join-Path $binDir 'muistio.exe'
        # A running muistio (an agent's MCP server) keeps the file open: Windows
        # lets it be renamed but not replaced. Leftovers go on the next install.
        Get-ChildItem -Path $binDir -Filter 'muistio-replaced-*.exe' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
        if (Test-Path $exe) {
            Rename-Item -Path $exe -NewName ("muistio-replaced-" + [DateTime]::UtcNow.ToString('yyyyMMddHHmmss') + ".exe")
        }
        Move-Item -Path (Join-Path $tmp "$name\muistio.exe") -Destination $exe
        Get-ChildItem -Path $binDir -Filter 'muistio-replaced-*.exe' -ErrorAction SilentlyContinue |
            Remove-Item -Force -ErrorAction SilentlyContinue
    }
    finally {
        Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
    }

    Write-Host "Installed $(& $exe --version) to $exe"

    $run = 'muistio'
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $onPath = ($userPath -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ieq $binDir.TrimEnd('\')) })
    if (-not $onPath) {
        if ($env:MUISTIO_NO_PATH) {
            $run = $exe
            Write-Host ''
            Write-Host "$binDir is not on your PATH; the commands below use the full path."
        }
        else {
            $newPath = if ($userPath) { $userPath.TrimEnd(';') + ';' + $binDir } else { $binDir }
            [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
            Write-Host ''
            Write-Host "Added $binDir to your user PATH. Terminals opened from now on find muistio."
        }
    }
    # This terminal too, whatever the user PATH says.
    if (-not ($env:Path -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ieq $binDir.TrimEnd('\')) })) {
        if (-not $env:MUISTIO_NO_PATH) { $env:Path = $env:Path.TrimEnd(';') + ';' + $binDir }
    }

    Write-Host ''
    Write-Host 'Next, connect it to your agent:'
    Write-Host "  $run install     # Claude Code; --agent codex|gemini|cursor for the others"
    Write-Host "  $run doctor      # check the setup"
}
