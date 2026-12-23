; Adds a Windows Firewall inbound allow rule so BT peers can connect to us.
; qBittorrent does the same at install time; without it, incoming peer
; connections are silently dropped and downloads crawl.
!macro NSIS_HOOK_POSTINSTALL
  nsExec::Exec 'netsh advfirewall firewall add rule name="FlashGet" dir=in action=allow program="$INSTDIR\flashget.exe" enable=yes profile=any'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  nsExec::Exec 'netsh advfirewall firewall delete rule name="FlashGet"'
!macroend
