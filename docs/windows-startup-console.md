# Windows startup console normalization

Visible interactive logon tasks use the classic Windows Console Host and CMD as their console owner. Python and PowerShell still execute their original scripts and receive their original arguments. Hidden supervisors are intentionally unchanged.

Run from the primary checkout, as the same Windows user that owns the desktop. Administrator elevation is required for tasks registered with administrator-owned ACLs.

    powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts\normalize_console_startup.ps1 -WhatIf
    powershell.exe -NoProfile -ExecutionPolicy Bypass -File scripts\normalize_console_startup.ps1

The migration only updates the allowlisted task actions, checks that principals, triggers, settings and disabled state are unchanged, saves the original task XML and console settings under LocalAppData, and never stops or starts tasks. It is safe to rerun after elevation if individual tasks were inaccessible. Existing processes keep their existing windows; the next logon or normal task restart uses the new actions. Restore the backed-up task definitions and registry values if necessary.

Microsoft documents the default console host GUIDs at https://support.microsoft.com/en-us/windows/apps/command-prompt-and-windows-powershell .
