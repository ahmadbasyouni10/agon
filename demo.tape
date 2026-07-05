# A VHS tape (https://github.com/charmbracelet/vhs) that records the README GIF.
# Render with:  vhs demo.tape   (produces demo.gif)
#
# It runs the zero-setup demo — three scripted agents race, the deterministic
# test judge picks the winner, and the winning patch is saved. No AI keys or
# network needed, so the recording is fast and reproducible.

Output demo.gif

Set FontSize 20
Set Width 1100
Set Height 640
Set Padding 24
Set Theme "Catppuccin Mocha"

Type "agon demo-race"
Sleep 500ms
Enter
Sleep 6s
