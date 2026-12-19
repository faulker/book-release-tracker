# Re-record from the project root: cargo build --release && vhs docs/images/demo.tape
# Only prints help text. No config, network, or real data is used.
Output docs/images/demo.gif
Set Shell "bash"
Set FontSize 15
Set Width 1500
Set Height 340
Set Padding 24
Set Theme "Catppuccin Mocha"
Set TypingSpeed 45ms

Hide
Type "source docs/images/demo-setup.sh && PS1='$ ' && clear" Enter
Sleep 1s
Show

Type "book-release-tracker --help | sed -n 3,9p" Sleep 400ms Enter
Sleep 4s
Type "book-release-tracker check --help | sed -n 1,3p" Sleep 400ms Enter
Sleep 4s
