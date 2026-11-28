; 安装/升级前先停掉桌面壳和它拉起的内置 tc。
; 否则旧 tc.exe 会锁住文件，NSIS 无法覆盖 bin\tc.exe，升级后仍跑旧内核。
!macro NSIS_HOOK_PREINSTALL
  nsExec::Exec 'taskkill /F /IM tongchuan-desktop.exe /T'
  nsExec::Exec 'taskkill /F /IM tc.exe /T'
  Sleep 800
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'taskkill /F /IM tongchuan-desktop.exe /T'
  nsExec::Exec 'taskkill /F /IM tc.exe /T'
  Sleep 800
!macroend
