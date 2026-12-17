# Turns on the Windows "Client for NFS" feature. Must run as administrator.
# Writes its result to enable-nfs-client.log next to this script.
$log = Join-Path $PSScriptRoot 'enable-nfs-client.log'
try {
    $r = Enable-WindowsOptionalFeature -Online -FeatureName ServicesForNFS-ClientOnly, ClientForNFS-Infrastructure -All -NoRestart -ErrorAction Stop
    "OK RestartNeeded=$($r.RestartNeeded)" | Out-File -Encoding utf8 $log
    Get-WindowsOptionalFeature -Online | Where-Object FeatureName -like '*NFS*' |
        Format-Table FeatureName, State -AutoSize | Out-String | Out-File -Append -Encoding utf8 $log
} catch {
    "FAILED $($_.Exception.Message)" | Out-File -Encoding utf8 $log
}
