# Checks the libraries in Cargo.lock against the known security problems on
# https://osv.dev (dot-sourced by _publish.ps1). Only their names and versions
# are sent.

# Returns what was found: Id, Where, Serious and Text. Throws if it can't tell.
function Find-LibraryProblems([string]$lock) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    $osv = 'https://api.osv.dev/v1'
    $libraries = @([regex]::Matches([IO.File]::ReadAllText($lock), 'name = "([^"]+)"\r?\nversion = "([^"]+)"\r?\nsource = "registry') |
            ForEach-Object { @{ package = @{ name = $_.Groups[1].Value; ecosystem = 'crates.io' }; version = $_.Groups[2].Value } })
    if (-not $libraries) { throw "no libraries found in $lock" }
    $body = @{ queries = $libraries } | ConvertTo-Json -Depth 5
    $answer = Invoke-RestMethod "$osv/querybatch" -Method Post -ContentType 'application/json' -Body $body -TimeoutSec 30
    $results = @($answer.results)
    if ($results.Count -ne $libraries.Count) { throw 'osv.dev gave an incomplete answer' }

    $where = @{}
    for ($i = 0; $i -lt $libraries.Count; $i++) {
        foreach ($v in @($results[$i].vulns | Where-Object { $_ })) {
            $where[$v.id] = @($where[$v.id]; "$($libraries[$i].package.name) $($libraries[$i].version)") | Where-Object { $_ }
        }
    }
    foreach ($id in @($where.Keys | Sort-Object)) {
        $v = Invoke-RestMethod "$osv/vulns/$id" -TimeoutSec 30
        if ($v.withdrawn) { continue }
        # The same problem is often listed twice: RustSec's own entry says more.
        if ($id -notlike 'RUSTSEC-*' -and @($v.aliases | Where-Object { $_ -and $where.ContainsKey($_) -and $_ -like 'RUSTSEC-*' })) { continue }
        # "unmaintained", "unsound" or "notice": good to know, no hole by itself.
        $note = @($v.affected | ForEach-Object { $_.database_specific.informational } | Where-Object { $_ }) | Select-Object -First 1
        $low = $v.database_specific.severity -eq 'LOW'
        [pscustomobject]@{
            Id = $id
            Where = $where[$id] -join ', '
            Serious = -not $note -and -not $low
            Text = "$(if ($note) { "$note`: " })$($v.summary)"
        }
    }
}
