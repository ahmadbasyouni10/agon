# A VHS tape (https://github.com/charmbracelet/vhs) that records the README GIF.
# Render with:  vhs demo.tape   (produces demo.gif)
#
# Three scripted agents, deterministic test judge, no API keys or network.

Output demo.gif
Require agon

Set Shell bash
Set FontSize 18
Set Width 1100
Set Height 800
Set Padding 24
Set Theme "Catppuccin Mocha"
Set TypingSpeed 40ms

Type "agon demo-race"
Sleep 400ms
Enter
Sleep 8s
