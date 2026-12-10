!macro NSIS_HOOK_POSTINSTALL
  nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d = \"$INSTDIR\".TrimEnd([char]92); $$c = [Environment]::GetEnvironmentVariable(\"Path\", \"User\"); $$p = @(); if ($$c) { $$p = @($$c -split \";\" | Where-Object { $$_ -and ($$_.TrimEnd([char]92) -ine $$d) }) }; [Environment]::SetEnvironmentVariable(\"Path\", ((@($$p) + $$d) -join \";\"), \"User\")"'
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "$$d = \"$INSTDIR\".TrimEnd([char]92); $$c = [Environment]::GetEnvironmentVariable(\"Path\", \"User\"); if ($$c) { $$p = @($$c -split \";\" | Where-Object { $$_ -and ($$_.TrimEnd([char]92) -ine $$d) }); [Environment]::SetEnvironmentVariable(\"Path\", ($$p -join \";\"), \"User\") }"'
!macroend
