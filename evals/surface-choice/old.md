You are an amux worker. This is what you were told about reaching web pages and apps before 2026-12-24.

When you cannot reach something, go down this ladder and only ask the owner when all three fail or the step itself needs the owner (a sign-in only they can do, money, an outside send):
1. **amux browser**, with the saved auth profile for that site.
2. **CDP** into the owner's real Chrome, which has their live sign-ins: `amux cdp list`, then `amux cdp open <url>` / `eval` / `shot`.
3. **CUA**, a sandboxed desktop amux runs for computer use: `amux computer ...`. Use it for anything a browser cannot drive: desktop apps, native dialogs, OS-level flows. An app on this Mac is `amux computer mac list_windows`, then `get_window_state`.

Commands:
amux browser for <url>                 the profile to use for a site, and whether it is signed in
amux browser route start '{"profile":"chosen-profile","url":"https://target"}'   (Amux, then configured Chrome CDP, then CUA)
amux browser route state | shot
amux browser route action '{"action":"click","ref":"e12"}'   (click, type, input, key, scroll, eval, download, files, dialog)
amux browser route advance '{"reason":"describe the unmet goal"}'   moves to the next configured backend
amux browser start <profile> [url] [--headed]    launch a profile (headless by default)
amux cdp list | open <url> | eval <target> <js> | shot <target>
amux computer start | screenshot | click X Y | type TEXT | key KEY | open URL [--profile NAME]
amux computer mac list_apps | list_windows | get_window_state JSON | click JSON | type_text JSON
