<#
Runs the same searches in RustySeek and in Windows Search and compares the time each one takes to
return the first 100 results with path, size and date.

Windows Search is asked through its documented SQL interface, without the delays of the Start menu
or Explorer windows, in two ways:
  prefix     words that BEGIN with the text; the quickest query it offers
  substring  the text anywhere in the name, which is what RustySeek always does
Its results are not sorted, which also saves it time. Every query runs once unmeasured first.

  powershell -ExecutionPolicy Bypass -File bench\compare-windows-search.ps1
#>
param(
    [string]$Rsk = (Join-Path $PSScriptRoot '..\target\release\rsk.exe'),
    [string]$Words = (Join-Path $PSScriptRoot 'words.txt'),
    [int]$Runs = 7
)
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [Text.Encoding]::UTF8
$columns = 'System.ItemPathDisplay, System.Size, System.DateModified'

if ((Get-Service WSearch).Status -ne 'Running') { throw 'The Windows Search service is not running.' }
$connection = New-Object System.Data.OleDb.OleDbConnection "Provider=Search.CollatorDSO;Extended Properties='Application=Windows'"
$connection.Open()

function Measure-Query([string]$sql) {
    $command = $connection.CreateCommand()
    $command.CommandText = $sql
    $command.CommandTimeout = 30
    $times = @()
    foreach ($run in 0..$Runs) {
        $watch = [Diagnostics.Stopwatch]::StartNew()
        $reader = $command.ExecuteReader()
        $rows = 0
        while ($reader.Read()) { $rows++; [void]$reader.GetValue(0) }
        $reader.Close()
        if ($run -gt 0) { $times += $watch.Elapsed.TotalMilliseconds }
    }
    $sorted = @($times | Sort-Object)
    [pscustomobject]@{ Rows = $rows; Ms = $sorted[[math]::Floor($sorted.Count / 2)] }
}

$ours = & $Rsk bench --words $Words | ConvertFrom-Csv
if ($LASTEXITCODE -ne 0) { throw 'rsk failed; run "rsk index" first.' }
$table = foreach ($our in $ours) {
    $word = $our.query.Replace("'", "''")
    $prefix = Measure-Query "SELECT TOP 100 $columns FROM SystemIndex WHERE SCOPE='file:' AND CONTAINS(System.FileName, '`"$word*`"')"
    $substring = Measure-Query "SELECT TOP 100 $columns FROM SystemIndex WHERE SCOPE='file:' AND System.FileName LIKE '%$word%'"
    $ms = [double]::Parse($our.milliseconds, [Globalization.CultureInfo]::InvariantCulture)
    [pscustomobject]@{
        Word            = $our.query
        'RustySeek ms'   = '{0:n2}' -f $ms
        'Prefix ms'     = '{0:n1}' -f $prefix.Ms
        'Substring ms'  = '{0:n1}' -f $substring.Ms
        'x prefix'      = [math]::Round($prefix.Ms / $ms, 1)
        'x substring'   = [math]::Round($substring.Ms / $ms, 1)
        'RustySeek finds' = $our.found
        'Windows shows' = "$($substring.Rows)$(if ($substring.Rows -eq 100) {'+'})"
    }
}
$connection.Close()
$table | Format-Table -AutoSize | Out-String -Width 200 | Write-Output

function Median($values) { $s = @($values | Sort-Object); $s[[math]::Floor($s.Count / 2)] }
foreach ($kind in 'prefix', 'substring') {
    $factors = $table | ForEach-Object { $_."x $kind" }
    $worst = ($factors | Measure-Object -Minimum).Minimum
    $verdict = if ($worst -ge 10) { 'target of 10x met for every word' } else { "target of 10x MISSED for $(@($factors | Where-Object { $_ -lt 10 }).Count) of $(@($factors).Count) words" }
    'Against {0} queries: {1}x faster in the median, {2}x at worst; {3}.' -f $kind, (Median $factors), $worst, $verdict
}
