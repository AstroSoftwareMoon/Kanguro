# path.ps1 add|remove <folder>: edit the user's PATH, entry by entry.
param([Parameter(Mandatory)][ValidateSet('add','remove')]$Action, [Parameter(Mandatory)]$Folder)
$old = [Environment]::GetEnvironmentVariable('Path', 'User')
$parts = @("$old".Split(';') | Where-Object { $_ -and $_.TrimEnd('\') -ne $Folder.TrimEnd('\') })
if ($Action -eq 'add') { $parts += $Folder }
[Environment]::SetEnvironmentVariable('Path', ($parts -join ';'), 'User')
