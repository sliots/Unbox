# End-to-end checks against a packaged build (unbox.exe + 7z.dll), driving the same
# plan -> worker -> verify -> commit pipeline as the window through `unbox extract`.
[CmdletBinding()]
param([Parameter(Mandatory)][string]$PackageDir)

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path (Join-Path $PackageDir 'unbox.exe')).Path
$work = Join-Path ([IO.Path]::GetTempPath()) ("unbox-smoke-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
$failures = [Collections.Generic.List[string]]::new()

function Invoke-Unbox([string[]]$Arguments) {
    $psi = [Diagnostics.ProcessStartInfo]::new($exe)
    foreach ($a in $Arguments) { $psi.ArgumentList.Add($a) }
    $psi.UseShellExecute = $false
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [Text.UTF8Encoding]::new($false)
    $psi.StandardErrorEncoding = [Text.UTF8Encoding]::new($false)
    $p = [Diagnostics.Process]::Start($psi)
    $err = $p.StandardError.ReadToEndAsync()
    $out = $p.StandardOutput.ReadToEnd()
    if (-not $p.WaitForExit(120000)) { $p.Kill(); throw "unbox $Arguments timed out" }
    [pscustomobject]@{ Code = $p.ExitCode; Out = $out.Trim(); Err = $err.Result.Trim() }
}

function Check([string]$Name, [scriptblock]$Body) {
    try {
        & $Body
        Write-Host "[PASS] $Name" -ForegroundColor Green
    } catch {
        Write-Host "[FAIL] $Name - $($_.Exception.Message)" -ForegroundColor Red
        $failures.Add($Name)
    }
}

function Assert([bool]$Condition, [string]$Message) { if (-not $Condition) { throw $Message } }

function Assert-NoLeftovers([string]$Dir) {
    $left = @(Get-ChildItem -LiteralPath $Dir -Force -Filter '.unzip_staging_*') + @(Get-ChildItem -LiteralPath $Dir -Force -Filter '.unbox_manifest_*')
    Assert ($left.Count -eq 0) "staging or manifest left behind: $($left.Name -join ', ')"
}

# Sample tree with nested and non-ASCII names.
$src = Join-Path $work 'src'
New-Item -ItemType Directory -Path (Join-Path $src '中文目录\深层') -Force | Out-Null
Set-Content -LiteralPath (Join-Path $src '中文目录\说明.txt') -Value 'hello unbox' -Encoding utf8
[IO.File]::WriteAllBytes((Join-Path $src '中文目录\深层\data.bin'), [byte[]](0..255 * 64))
Set-Content -LiteralPath (Join-Path $src 'root.txt') -Value 'root' -Encoding utf8

Check 'version' {
    $r = Invoke-Unbox @('--version')
    Assert ($r.Code -eq 0 -and $r.Out -match '^unbox \d+\.\d+\.\d+') "unexpected: $($r.Out) $($r.Err)"
}

$zipDir = Join-Path $work 'zip'
New-Item -ItemType Directory -Path $zipDir | Out-Null
$zip = Join-Path $zipDir 'sample.zip'
Compress-Archive -Path (Join-Path $src '*') -DestinationPath $zip

Check 'zip with unicode names' {
    $r = Invoke-Unbox @('extract', $zip)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    $out = Join-Path $zipDir 'sample'
    Assert ($r.Out -eq $out) "target was '$($r.Out)'"
    Assert ((Get-Content -LiteralPath (Join-Path $out '中文目录\说明.txt') -Raw).Trim() -eq 'hello unbox') 'content mismatch'
    $a = (Get-FileHash (Join-Path $src '中文目录\深层\data.bin')).Hash
    $b = (Get-FileHash (Join-Path $out '中文目录\深层\data.bin')).Hash
    Assert ($a -eq $b) 'binary content mismatch'
    Assert-NoLeftovers $zipDir
}

Check 'existing target gets a (2) suffix' {
    $r = Invoke-Unbox @('extract', $zip)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert ($r.Out -eq (Join-Path $zipDir 'sample (2)')) "target was '$($r.Out)'"
}

Check 'single same-name root collapses' {
    $dir = Join-Path $work 'collapse'
    New-Item -ItemType Directory -Path (Join-Path $dir 'proj') -Force | Out-Null
    Set-Content -LiteralPath (Join-Path $dir 'proj\x.txt') -Value 'x'
    $archive = Join-Path $dir 'proj.zip'
    Compress-Archive -Path (Join-Path $dir 'proj') -DestinationPath $archive
    Remove-Item -LiteralPath (Join-Path $dir 'proj') -Recurse
    $r = Invoke-Unbox @('extract', $archive)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert (Test-Path -LiteralPath (Join-Path $dir 'proj\x.txt')) 'expected proj\x.txt'
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'proj\proj'))) 'root was not collapsed'
}

Check 'tar.gz expands the inner tar' {
    $dir = Join-Path $work 'tgz'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $archive = Join-Path $dir 'bundle.tar.gz'
    tar -czf $archive -C $src root.txt
    if ($LASTEXITCODE -ne 0) { throw 'tar failed' }
    $r = Invoke-Unbox @('extract', $archive)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert ((Get-Content -LiteralPath (Join-Path $dir 'bundle\root.txt') -Raw).Trim() -eq 'root') 'missing root.txt'
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'bundle\bundle.tar'))) 'inner tar was not expanded'
    Assert-NoLeftovers $dir
}

Check 'tar.gz is streamed: many files, ./ prefixes, recycle' {
    $dir = Join-Path $work 'tgz-many'
    $tree = Join-Path $work 'tgz-tree'
    New-Item -ItemType Directory -Path (Join-Path $tree 'a\b'), $dir -Force | Out-Null
    for ($i = 0; $i -lt 300; $i++) { Set-Content -LiteralPath (Join-Path $tree "a\b\f$i.txt") -Value "file $i" }
    $big = [byte[]]::new(3MB); [Random]::new(7).NextBytes($big)
    [IO.File]::WriteAllBytes((Join-Path $tree 'a\big.bin'), $big)
    $archive = Join-Path $dir 'many.tgz'
    tar -czf $archive -C $tree .
    if ($LASTEXITCODE -ne 0) { throw 'tar failed' }
    $r = Invoke-Unbox @('extract', $archive, '--recycle')
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    $out = Join-Path $dir 'many'
    Assert ($r.Out -eq $out) "target was '$($r.Out)'"
    Assert (@(Get-ChildItem -LiteralPath (Join-Path $out 'a\b') -File).Count -eq 300) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Select-Object -First 20 | Out-String)"
    Assert ((Get-FileHash (Join-Path $out 'a\big.bin')).Hash -eq (Get-FileHash (Join-Path $tree 'a\big.bin')).Hash) 'big file mismatch'
    Assert (-not (Test-Path -LiteralPath $archive)) "source archive was not recycled: $($r.Err)"
    Assert-NoLeftovers $dir
}

Check 'tar.gz whose payload is not a tar is rejected' {
    $dir = Join-Path $work 'tgz-fake'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $gz = Join-Path $dir 'fake.tar.gz'
    $outStream = [IO.File]::Create($gz)
    $g = [IO.Compression.GZipStream]::new($outStream, [IO.Compression.CompressionLevel]::Optimal)
    $text = [Text.Encoding]::ASCII.GetBytes(('not a tar archive ' * 100))
    $g.Write($text, 0, $text.Length); $g.Dispose()
    $r = Invoke-Unbox @('extract', $gz)
    Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'fake'))) 'output delivered'
    Assert-NoLeftovers $dir
}

Check 'damaged tar.gz is rejected without leftovers' {
    $dir = Join-Path $work 'tgz-bad'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $good = Join-Path $dir 'good.tgz'
    # (Windows tar cannot store the non-ASCII sample names.)
    tar -czf $good -C $work tgz-tree
    if ($LASTEXITCODE -ne 0) { throw 'tar failed' }
    $bytes = [IO.File]::ReadAllBytes($good)
    $bytes[$bytes.Length - 6] = $bytes[$bytes.Length - 6] -bxor 0xFF
    [IO.File]::WriteAllBytes((Join-Path $dir 'bad.tgz'), $bytes)
    Remove-Item -LiteralPath $good
    $r = Invoke-Unbox @('extract', (Join-Path $dir 'bad.tgz'))
    Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'bad'))) 'output delivered'
    Assert-NoLeftovers $dir
}

Check 'mark of the web reaches every file' {
    $dir = Join-Path $work 'motw'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $archive = Join-Path $dir 'web.zip'
    Copy-Item -LiteralPath $zip -Destination $archive
    Set-Content -LiteralPath $archive -Stream Zone.Identifier -Value "[ZoneTransfer]`r`nZoneId=3"
    $r = Invoke-Unbox @('extract', $archive)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    $files = @(Get-ChildItem -LiteralPath (Join-Path $dir 'web') -Recurse -File)
    Assert ($files.Count -ge 3) "only $($files.Count) files"
    foreach ($f in $files) {
        $zone = Get-Content -LiteralPath $f.FullName -Stream Zone.Identifier -ErrorAction SilentlyContinue
        Assert ("$zone" -match 'ZoneId=3') "no zone on $($f.Name)"
    }
}

Check 'plain gzip stream keeps one layer' {
    $dir = Join-Path $work 'gz'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $plain = Join-Path $dir 'notes.txt'
    Set-Content -LiteralPath $plain -Value 'stream' -Encoding ascii
    $gz = "$plain.gz"
    $in = [IO.File]::OpenRead($plain); $outStream = [IO.File]::Create($gz)
    $g = [IO.Compression.GZipStream]::new($outStream, [IO.Compression.CompressionLevel]::Optimal)
    $in.CopyTo($g); $g.Dispose(); $in.Dispose()
    Remove-Item -LiteralPath $plain
    $r = Invoke-Unbox @('extract', $gz)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert (Test-Path -LiteralPath (Join-Path $dir 'notes.txt\notes.txt')) "unexpected layout: $(Get-ChildItem -Recurse $dir | Out-String)"
}

Check 'damaged archive is rejected without leftovers' {
    $dir = Join-Path $work 'bad'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $bytes = [IO.File]::ReadAllBytes($zip)
    $broken = Join-Path $dir 'broken.zip'
    [IO.File]::WriteAllBytes($broken, $bytes[0..([int]($bytes.Length * 0.6))])
    $r = Invoke-Unbox @('extract', $broken)
    Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'broken'))) 'partial output delivered'
    Assert-NoLeftovers $dir
}

Check 'extract here spreads the content into the folder' {
    $dir = Join-Path $work 'here'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $archive = Join-Path $dir 'loose.zip'
    Compress-Archive -Path (Join-Path $src '*') -DestinationPath $archive
    Set-Content -LiteralPath (Join-Path $dir 'root.txt') -Value 'already here'
    $r = Invoke-Unbox @('extract', $archive, '--here')
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert ($r.Out -eq $dir) "target was '$($r.Out)'"
    Assert (Test-Path -LiteralPath (Join-Path $dir '中文目录\深层\data.bin')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
    Assert ((Get-Content -LiteralPath (Join-Path $dir 'root.txt') -Raw).Trim() -eq 'already here') 'existing file was overwritten'
    Assert (Test-Path -LiteralPath (Join-Path $dir 'root (2).txt')) 'clashing file was not renamed'
    Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'loose'))) 'target folder left behind'
    Assert-NoLeftovers $dir
}

Check 'pick entries: only the selected files, the source is never recycled' {
    $dir = Join-Path $work 'only'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $archive = Join-Path $dir 'pick.zip'
    Copy-Item -LiteralPath $zip -Destination $archive
    $r = Invoke-Unbox @('extract', $archive, '--only', 'data.bin', '--recycle')
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    $out = Join-Path $dir 'pick'
    Assert (Test-Path -LiteralPath (Join-Path $out '中文目录\深层\data.bin')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
    Assert (-not (Test-Path -LiteralPath (Join-Path $out 'root.txt'))) 'unselected file extracted'
    Assert (-not (Test-Path -LiteralPath (Join-Path $out '中文目录\说明.txt'))) 'unselected file extracted'
    Assert (Test-Path -LiteralPath $archive) 'source archive was recycled after a partial pick'
    Assert-NoLeftovers $dir
}

Check 'extract into another folder' {
    $dir = Join-Path $work 'to'
    $dest = Join-Path $work 'to-dest'
    New-Item -ItemType Directory -Path $dir, $dest | Out-Null
    $archive = Join-Path $dir 'moved.zip'
    Copy-Item -LiteralPath $zip -Destination $archive
    $r = Invoke-Unbox @('extract', $archive, '--to', $dest)
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert ($r.Out -eq (Join-Path $dest 'moved')) "target was '$($r.Out)'"
    Assert (Test-Path -LiteralPath (Join-Path $dest 'moved\root.txt')) 'missing root.txt'
    Assert (Test-Path -LiteralPath $archive) 'source archive was removed'
    Assert-NoLeftovers $dir
    Assert-NoLeftovers $dest
}

foreach ($format in 'zip', '7z') {
    Check "compress a folder and loose files to $format, then extract it again" {
        $dir = Join-Path $work "pack-$format"
        New-Item -ItemType Directory -Path $dir | Out-Null
        Copy-Item -LiteralPath (Join-Path $src '中文目录') -Destination $dir -Recurse
        Copy-Item -LiteralPath (Join-Path $src 'root.txt') -Destination $dir
        $r = Invoke-Unbox @('compress', '--format', $format, (Join-Path $dir '中文目录'))
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert ($r.Out -eq (Join-Path $dir "中文目录.$format")) "archive was '$($r.Out)'"
        $r2 = Invoke-Unbox @('compress', '--format', $format, (Join-Path $dir '中文目录'), (Join-Path $dir 'root.txt'))
        Assert ($r2.Code -eq 0) "exit $($r2.Code): $($r2.Err)"
        Assert ($r2.Out -eq (Join-Path $dir "pack-$format.$format")) "archive was '$($r2.Out)'"
        Assert (-not @(Get-ChildItem -LiteralPath $dir -Force -Filter '.unbox_compress_*')) 'temporary file left behind'
        $out = Join-Path $work "unpacked-$format"
        New-Item -ItemType Directory -Path $out | Out-Null
        $x = Invoke-Unbox @('extract', $r2.Out, '--to', $out)
        Assert ($x.Code -eq 0) "extract exit $($x.Code): $($x.Err)"
        $a = (Get-FileHash (Join-Path $src '中文目录\深层\data.bin')).Hash
        $b = (Get-FileHash (Join-Path $x.Out '中文目录\深层\data.bin')).Hash
        Assert ($a -eq $b) "content mismatch: $(Get-ChildItem -Recurse -Name $out | Out-String)"
        Assert ((Get-Content -LiteralPath (Join-Path $x.Out 'root.txt') -Raw).Trim() -eq 'root') 'root.txt mismatch'
    }
}

Check 'test: an intact archive passes, a truncated one does not' {
    $r = Invoke-Unbox @('test', $zip)
    Assert ($r.Code -eq 0 -and $r.Out -eq 'OK') "exit $($r.Code): $($r.Out) $($r.Err)"
    Assert ($r.Err -match '全部校验通过') "message: $($r.Err)"
    Assert (-not @(Get-ChildItem -LiteralPath $zipDir -Force -Filter '.unzip_staging_*')) 'test created a staging folder'
    $dir = Join-Path $work 'test-bad'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $bytes = [IO.File]::ReadAllBytes($zip)
    $broken = Join-Path $dir 'broken.zip'
    [IO.File]::WriteAllBytes($broken, $bytes[0..([int]($bytes.Length * 0.6))])
    $r = Invoke-Unbox @('test', $broken)
    Assert ($r.Code -ne 0) "truncated archive passed: $($r.Out) $($r.Err)"
    Assert (@(Get-ChildItem -LiteralPath $dir -Force).Count -eq 1) 'test left files behind'
}

foreach ($format in 'zip', '7z') {
    Check "compress to $format with a password and the store level, test, extract" {
        $dir = Join-Path $work "pack-pw-$format"
        New-Item -ItemType Directory -Path $dir | Out-Null
        Copy-Item -LiteralPath (Join-Path $src '中文目录') -Destination $dir -Recurse
        # Its own password per format: a password that worked once is remembered.
        $pw = "pa55 word $format"
        $cmd = @('compress', '--format', $format, '--level', '0', '--password', $pw)
        if ($format -eq '7z') { $cmd += '--encrypt-names' }
        $r = Invoke-Unbox ($cmd + @((Join-Path $dir '中文目录')))
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        $w = Invoke-Unbox @('test', $r.Out, '--password', 'wrong')
        Assert ($w.Code -ne 0) "wrong password passed: $($w.Out) $($w.Err)"
        $t = Invoke-Unbox @('test', $r.Out, '--password', $pw)
        Assert ($t.Code -eq 0) "test exit $($t.Code): $($t.Out) $($t.Err)"
        $out = Join-Path $work "pack-pw-out-$format"
        New-Item -ItemType Directory -Path $out | Out-Null
        $x = Invoke-Unbox @('extract', $r.Out, '--to', $out, '--password', $pw)
        Assert ($x.Code -eq 0) "extract exit $($x.Code): $($x.Err)"
        $a = (Get-FileHash (Join-Path $src '中文目录\深层\data.bin')).Hash
        $found = @(Get-ChildItem -LiteralPath $out -Recurse -Filter 'data.bin')
        Assert ($found.Count -eq 1) "unexpected layout: $(Get-ChildItem -Recurse -Name $out | Out-String)"
        Assert ($a -eq (Get-FileHash $found[0].FullName).Hash) 'content mismatch'
    }

    Check "add to an existing $format archive, replacing a same-named entry" {
        $dir = Join-Path $work "pack-add-$format"
        New-Item -ItemType Directory -Path $dir | Out-Null
        Set-Content -LiteralPath (Join-Path $dir 'note.txt') -Value 'old' -Encoding utf8
        Copy-Item -LiteralPath (Join-Path $src '中文目录') -Destination $dir -Recurse
        $r = Invoke-Unbox @('compress', '--format', $format, (Join-Path $dir 'note.txt'))
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Set-Content -LiteralPath (Join-Path $dir 'note.txt') -Value 'new' -Encoding utf8
        $u = Invoke-Unbox @('compress', '--update', $r.Out, (Join-Path $dir 'note.txt'), (Join-Path $dir '中文目录'))
        Assert ($u.Code -eq 0 -and $u.Out -eq $r.Out) "update exit $($u.Code): $($u.Out) $($u.Err)"
        Assert (-not @(Get-ChildItem -LiteralPath $dir -Force -Filter '.unbox_compress_*')) 'temporary file left behind'
        $out = Join-Path $work "pack-add-out-$format"
        New-Item -ItemType Directory -Path $out | Out-Null
        $x = Invoke-Unbox @('extract', $r.Out, '--to', $out)
        Assert ($x.Code -eq 0) "extract exit $($x.Code): $($x.Err)"
        Assert ((Get-Content -LiteralPath (Join-Path $x.Out 'note.txt') -Raw).Trim() -eq 'new') "note.txt not replaced: $(Get-ChildItem -Recurse -Name $out | Out-String)"
        Assert (Test-Path -LiteralPath (Join-Path $x.Out '中文目录\深层\data.bin')) "added folder missing: $(Get-ChildItem -Recurse -Name $out | Out-String)"
    }
}

Check 'compress into 7z volumes, then extract from the first volume' {
    $dir = Join-Path $work 'pack-vol'
    New-Item -ItemType Directory -Path $dir | Out-Null
    $blob = [byte[]]::new(3MB); [Random]::new(5).NextBytes($blob)
    [IO.File]::WriteAllBytes((Join-Path $dir 'big.bin'), $blob)
    $r = Invoke-Unbox @('compress', '--format', '7z', '--level', '0', '--volume', '1', (Join-Path $dir 'big.bin'))
    Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
    Assert ($r.Out -eq (Join-Path $dir 'big.7z.001')) "first volume was '$($r.Out)'"
    $parts = @(Get-ChildItem -LiteralPath $dir -Filter 'big.7z.*')
    Assert ($parts.Count -eq 4) "volumes: $($parts.Name -join ', ')"
    Assert (-not @(Get-ChildItem -LiteralPath $dir -Force -Filter '.unbox_compress_*')) 'temporary file left behind'
    $out = Join-Path $work 'pack-vol-out'
    New-Item -ItemType Directory -Path $out | Out-Null
    $x = Invoke-Unbox @('extract', $r.Out, '--to', $out)
    Assert ($x.Code -eq 0) "extract exit $($x.Code): $($x.Err)"
    $found = @(Get-ChildItem -LiteralPath $out -Recurse -Filter 'big.bin')
    Assert ($found.Count -eq 1) "unexpected layout: $(Get-ChildItem -Recurse -Name $out | Out-String)"
    Assert ((Get-FileHash (Join-Path $dir 'big.bin')).Hash -eq (Get-FileHash $found[0].FullName).Hash) 'content mismatch'
}

# Encrypted archives need the 7-Zip command line (preinstalled on GitHub's Windows images).
$sevenZip = Join-Path $env:ProgramFiles '7-Zip\7z.exe'
function New-Encrypted([string]$Archive, [string]$Password, [string[]]$Switches) {
    & $sevenZip a -bso0 -bsp0 "-p$Password" @Switches $Archive (Join-Path $src '*') | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "7z a failed for $Archive" }
}

if (Test-Path -LiteralPath $sevenZip) {
    Check 'password guessed from a folder word (encrypted headers)' {
        $dir = Join-Path $work 'pw1\资料 s3cret 合集'
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        $archive = Join-Path $dir 'data.7z'
        New-Encrypted $archive 's3cret' @('-mhe=on')
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert ((Get-Content -LiteralPath (Join-Path $dir 'data\root.txt') -Raw).Trim() -eq 'root') 'missing root.txt'
        Assert-NoLeftovers $dir
    }

    Check 'password guessed from the archive name (zip AES)' {
        $dir = Join-Path $work 'pw2'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $archive = Join-Path $dir 'hunter2.zip'
        New-Encrypted $archive 'hunter2' @('-mem=AES256')
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'hunter2\中文目录\深层\data.bin')) 'missing data.bin'
    }

    Check 'password guessed for split 7z volumes' {
        $dir = Join-Path $work 'pw3\vault'
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        $archive = Join-Path $dir 'parts.7z'
        New-Encrypted $archive 'vault' @('-v8k', '-mx=0')
        $r = Invoke-Unbox @('extract', "$archive.001")
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'parts\root.txt')) "unexpected layout: $(Get-ChildItem -Recurse $dir | Out-String)"
        Assert-NoLeftovers $dir
    }

    Check 'explicit password and wrong password' {
        $dir = Join-Path $work 'pw4'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $archive = Join-Path $dir 'locked.7z'
        New-Encrypted $archive 'Not-Guessable-9' @()
        $bad = Invoke-Unbox @('extract', $archive, '--password', 'nope')
        Assert ($bad.Code -ne 0) "wrong password succeeded: $($bad.Out)"
        Assert ($bad.Err -match '密码错误') "message: $($bad.Err)"
        Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'locked'))) 'output delivered with a wrong password'
        Assert-NoLeftovers $dir
        $good = Invoke-Unbox @('extract', $archive, '--password', 'Not-Guessable-9')
        Assert ($good.Code -eq 0) "exit $($good.Code): $($good.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'locked\root.txt')) 'missing root.txt'
    }

    Check 'password book: a typed password is remembered and tried first' {
        $book = Invoke-Unbox @('passwords')
        Assert ($book.Out -match '1 次\s+Not-Guessable-9') "book: $($book.Out)"
        $dir = Join-Path $work 'pw-book'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $archive = Join-Path $dir 'other-name.7z'
        New-Encrypted $archive 'Not-Guessable-9' @('-mhe=on')
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'other-name\root.txt')) 'missing root.txt'
        $book = Invoke-Unbox @('passwords')
        Assert ($book.Out -match '2 次\s+Not-Guessable-9') "book: $($book.Out)"
        Assert (-not ($book.Out -match 'nope')) "a wrong password was kept: $($book.Out)"
        $c = Invoke-Unbox @('passwords', 'clear')
        Assert ($c.Code -eq 0) "clear exit $($c.Code): $($c.Err)"
        Assert ((Invoke-Unbox @('passwords')).Out -match '空') 'book not cleared'
    }

    Check 'password guessed from a folder three levels up' {
        $dir = Join-Path $work 'pw5\Top Key\a\b'
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
        $archive = Join-Path $dir 'deep.7z'
        New-Encrypted $archive 'Key' @('-mhe=on')
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'deep\root.txt')) 'missing root.txt'
    }

    Check 'disguised archive inside an archive is unpacked' {
        $dir = Join-Path $work 'nested'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $inner = Join-Path $dir 'payload.7z'
        & $sevenZip a -bso0 -bsp0 $inner (Join-Path $src '*') | Out-Null
        Move-Item -LiteralPath $inner -Destination (Join-Path $dir 'movie.mp4')
        $archive = Join-Path $dir 'outer.zip'
        & $sevenZip a -bso0 -bsp0 $archive (Join-Path $dir 'movie.mp4') | Out-Null
        Remove-Item -LiteralPath (Join-Path $dir 'movie.mp4')
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'outer\root.txt')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
        # Like the source archive, the unpacked inner archive is kept unless recycling.
        Assert (Test-Path -LiteralPath (Join-Path $dir 'outer\movie.mp4')) 'inner archive was not kept'
        Assert (Test-Path -LiteralPath $archive) 'source archive was removed'
        Assert-NoLeftovers $dir

        $r = Invoke-Unbox @('extract', $archive, '--recycle')
        Assert ($r.Code -eq 0) "recycle exit $($r.Code): $($r.Err)"
        $out = Join-Path $dir 'outer (2)'
        Assert (Test-Path -LiteralPath (Join-Path $out 'root.txt')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
        Assert (-not (Test-Path -LiteralPath (Join-Path $out 'movie.mp4'))) "inner archive was not recycled: $($r.Err)"
        Assert (-not (Test-Path -LiteralPath $archive)) "source archive was not recycled: $($r.Err)"
    }

    Check 'inner archive with an unknown password is kept as it is' {
        $dir = Join-Path $work 'inner-locked'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $inner = Join-Path $dir 'vault.7z'
        New-Encrypted $inner 'Not-Guessable-7' @('-mhe=on')
        $archive = Join-Path $dir 'carrier.zip'
        & $sevenZip a -bso0 -bsp0 $archive $inner | Out-Null
        Remove-Item -LiteralPath $inner
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'carrier\vault.7z')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
        Assert-NoLeftovers $dir
    }

    Check 'damaged archive: decoded files can be kept with --salvage' {
        $dir = Join-Path $work 'salvage'
        $parts = Join-Path $work 'salvage-src'
        New-Item -ItemType Directory -Path $dir, $parts | Out-Null
        Set-Content -LiteralPath (Join-Path $parts 'a.txt') -Value 'first'
        $blob = [byte[]]::new(256KB); [Random]::new(3).NextBytes($blob)
        [IO.File]::WriteAllBytes((Join-Path $parts 'b.bin'), $blob)
        Set-Content -LiteralPath (Join-Path $parts 'c.txt') -Value 'last'
        $archive = Join-Path $dir 'broken.zip'
        Push-Location $parts
        & $sevenZip a -bso0 -bsp0 -tzip -mx=0 $archive a.txt b.bin c.txt | Out-Null
        Pop-Location
        $bytes = [IO.File]::ReadAllBytes($archive)
        $middle = [int]($bytes.Length / 2)
        $bytes[$middle] = $bytes[$middle] -bxor 0xFF
        [IO.File]::WriteAllBytes($archive, $bytes)

        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
        Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'broken'))) 'output delivered without --salvage'
        Assert-NoLeftovers $dir

        $r = Invoke-Unbox @('extract', $archive, '--salvage')
        Assert ($r.Code -eq 2) "exit $($r.Code): $($r.Out) $($r.Err)"
        Assert ((Get-Content -LiteralPath (Join-Path $dir 'broken\a.txt') -Raw).Trim() -eq 'first') "a.txt: $($r.Err)"
        Assert ((Get-Content -LiteralPath (Join-Path $dir 'broken\c.txt') -Raw).Trim() -eq 'last') "c.txt: $($r.Err)"
        Assert ($r.Err -match 'b\.bin') "damaged file not named: $($r.Err)"
        Assert (Test-Path -LiteralPath $archive) 'source archive was removed'
        Assert-NoLeftovers $dir

        $t = Invoke-Unbox @('test', $archive)
        Assert ($t.Code -eq 2) "test exit $($t.Code): $($t.Out) $($t.Err)"
        Assert ($t.Err -match 'b\.bin') "test did not name the damaged file: $($t.Err)"
    }

    Check 'lone document is not unpacked' {
        $dir = Join-Path $work 'doc'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $docx = Join-Path $dir 'report.docx'
        & $sevenZip a -bso0 -bsp0 -tzip $docx (Join-Path $src 'root.txt') | Out-Null
        $archive = Join-Path $dir 'doc.zip'
        & $sevenZip a -bso0 -bsp0 $archive $docx | Out-Null
        Remove-Item -LiteralPath $docx
        $r = Invoke-Unbox @('extract', $archive)
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'doc\report.docx')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
    }

    function New-SplitSet([string]$Dir, [string]$Archive, [string[]]$Switches) {
        New-Item -ItemType Directory -Path $Dir | Out-Null
        & $sevenZip a -bso0 -bsp0 -mx=0 -v4k @Switches $Archive (Join-Path $src '*') | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "7z a failed for $Archive" }
        $parts = @(Get-ChildItem -LiteralPath $Dir -File | Sort-Object Name)
        Assert ($parts.Count -ge 3) "only $($parts.Count) volumes"
        $parts
    }

    Check 'split 7z volumes: any volume starts the set, recycle takes every volume' {
        $dir = Join-Path $work 'split'
        $archive = Join-Path $dir 'movie.7z'
        $parts = New-SplitSet $dir $archive @()
        $r = Invoke-Unbox @('extract', "$archive.002")
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert ($r.Out -eq (Join-Path $dir 'movie')) "target was '$($r.Out)'"
        $a = (Get-FileHash (Join-Path $src '中文目录\深层\data.bin')).Hash
        $b = (Get-FileHash (Join-Path $dir 'movie\中文目录\深层\data.bin')).Hash
        Assert ($a -eq $b) 'binary content mismatch'
        Assert (@(Get-ChildItem -LiteralPath $dir -Filter 'movie.7z.*').Count -eq $parts.Count) 'volumes were removed'
        Assert-NoLeftovers $dir

        $r = Invoke-Unbox @('extract', "$archive.001", '--recycle')
        Assert ($r.Code -eq 0) "recycle exit $($r.Code): $($r.Err)"
        Assert (Test-Path -LiteralPath (Join-Path $dir 'movie (2)\root.txt')) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
        $left = @(Get-ChildItem -LiteralPath $dir -Filter 'movie.7z.*')
        Assert ($left.Count -eq 0) "volumes not recycled: $($left.Name -join ', ') $($r.Err)"
    }

    Check 'missing split volumes are named' {
        $dir = Join-Path $work 'split-gap'
        $archive = Join-Path $dir 'gap.7z'
        $parts = New-SplitSet $dir $archive @()
        Remove-Item -LiteralPath "$archive.002"
        $r = Invoke-Unbox @('extract', "$archive.001")
        Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
        Assert ($r.Err -match 'gap\.7z\.002') "message: $($r.Err)"
        Assert (-not (Test-Path -LiteralPath (Join-Path $dir 'gap'))) 'output delivered'
        Assert-NoLeftovers $dir

        $dir = Join-Path $work 'split-tail'
        $archive = Join-Path $dir 'tail.7z'
        $parts = New-SplitSet $dir $archive @()
        $last = $parts[-1]
        Remove-Item -LiteralPath $last.FullName
        $r = Invoke-Unbox @('extract', "$archive.001")
        Assert ($r.Code -eq 1) "exit $($r.Code): $($r.Out)"
        Assert ($r.Err -match [regex]::Escape($last.Name)) "message: $($r.Err)"
        Assert-NoLeftovers $dir
    }

    Check 'split zip volumes' {
        $dir = Join-Path $work 'split-zip'
        $archive = Join-Path $dir 'bundle.zip'
        New-SplitSet $dir $archive @('-tzip') | Out-Null
        $r = Invoke-Unbox @('extract', "$archive.001")
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        Assert ((Get-Content -LiteralPath (Join-Path $dir 'bundle\中文目录\说明.txt') -Raw).Trim() -eq 'hello unbox') "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
    }

    Check 'plain split file is joined' {
        $dir = Join-Path $work 'split-plain'
        New-Item -ItemType Directory -Path $dir | Out-Null
        $bytes = [IO.File]::ReadAllBytes((Join-Path $src '中文目录\深层\data.bin'))
        $n = 0
        for ($i = 0; $i -lt $bytes.Length; $i += 6000) {
            $n++
            $end = [Math]::Min($i + 6000, $bytes.Length) - 1
            [IO.File]::WriteAllBytes((Join-Path $dir ('blob.bin.{0:000}' -f $n)), [byte[]]$bytes[$i..$end])
        }
        $r = Invoke-Unbox @('extract', (Join-Path $dir 'blob.bin.001'))
        Assert ($r.Code -eq 0) "exit $($r.Code): $($r.Err)"
        $joined = @(Get-ChildItem -LiteralPath $r.Out -Recurse -File -Filter 'blob.bin')
        Assert ($joined.Count -eq 1) "unexpected layout: $(Get-ChildItem -Recurse -Name $dir | Out-String)"
        Assert ((Get-FileHash $joined[0].FullName).Hash -eq (Get-FileHash (Join-Path $src '中文目录\深层\data.bin')).Hash) 'joined content mismatch'
    }
} else {
    Write-Warning "7-Zip not found at $sevenZip; password checks skipped."
}

Check 'register / status / unregister' {
    $r = Invoke-Unbox @('register', '--no-settings')
    Assert ($r.Code -eq 0) "register exit $($r.Code): $($r.Err)"
    $s = Invoke-Unbox @('status')
    Assert ($s.Out -match '完整登记') "status: $($s.Out)"
    $icon = (Get-ItemProperty 'HKCU:\Software\Classes\Unbox.7z\DefaultIcon').'(default)'
    Assert ($icon -match 'unbox\.exe",-\d+$') "icon: $icon"
    $menu = 'HKCU:\Software\Classes\SystemFileAssociations\.7z\shell\Unbox'
    $sub = (Get-ItemProperty $menu).ExtendedSubCommandsKey
    Assert ($sub -eq 'Unbox.Menu.Archive') "context menu: $sub"
    $verb = (Get-ItemProperty "HKCU:\Software\Classes\$sub\shell\2here\command").'(default)'
    Assert ($verb -match 'unbox\.exe" --here "%1"$') "context menu: $verb"
    $label = { (Get-ItemProperty 'HKCU:\Software\Classes\Unbox.Menu.Settings\shell\1PlaySound').MUIVerb }
    $before = & $label
    $t = Invoke-Unbox @('settings', 'toggle', 'PlaySound')
    Assert ($t.Code -eq 0) "toggle exit $($t.Code): $($t.Err)"
    $after = & $label
    Assert ($before -ne $after -and $after -match '提示音') "label '$before' -> '$after'"
    Invoke-Unbox @('settings', 'toggle', 'PlaySound') | Out-Null
    Assert ((& $label) -eq $before) 'label did not switch back'
    Assert (-not (Test-Path 'HKCU:\Software\Classes\SystemFileAssociations\.7z\shell\Unbox.ExtractHere')) 'legacy verb left behind'
    Assert (Test-Path 'HKCU:\Software\Classes\Unbox.Menu.Settings\shell\9Passwords\command') 'no password book item'
    Assert (Test-Path 'HKCU:\Software\Classes\Unbox.Menu.Any\shell\6pack\command') 'no compress options item'
    foreach ($item in '3preview', '3test', '4zip', '5sevenzip', '6pack') {
        Assert (Test-Path "HKCU:\Software\Classes\Unbox.Menu.Archive\shell\$item\command") "archive menu lacks $item"
    }
    $zipVerb = (Get-ItemProperty 'HKCU:\Software\Classes\Unbox.Menu.Any\shell\4zip\command').'(default)'
    Assert ($zipVerb -match 'unbox\.exe" --compress zip "%1"$') "compress verb: $zipVerb"
    foreach ($key in 'HKCU:\Software\Classes\*\shell\Unbox', 'HKCU:\Software\Classes\Directory\shell\Unbox') {
        Assert ((Get-ItemProperty -LiteralPath $key).ExtendedSubCommandsKey -eq 'Unbox.Menu.Any') "no menu at $key"
    }
    $u = Invoke-Unbox @('unregister')
    Assert ($u.Code -eq 0) "unregister exit $($u.Code): $($u.Err)"
    Assert (-not (Test-Path 'HKCU:\Software\Classes\Unbox.7z')) 'ProgID left behind'
    Assert (-not (Test-Path $menu)) 'context menu left behind'
    Assert (-not (Test-Path 'HKCU:\Software\Classes\Unbox.Menu.Archive')) 'menu items left behind'
    Assert (-not (Test-Path -LiteralPath 'HKCU:\Software\Classes\*\shell\Unbox')) 'file menu left behind'
}

Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
if ($failures.Count -gt 0) {
    throw "$($failures.Count) smoke test(s) failed: $($failures -join ', ')"
}
Write-Host 'All smoke tests passed.' -ForegroundColor Green
