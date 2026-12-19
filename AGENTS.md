# smartfans

- Never write a real PWM file or run the daemon with fan control on a development machine. Use a fake hwmon tree or observe mode.
- Any failure must end with the fans at full speed. A change that adds a way to fail or exit needs a fault-injection test proving it.
- Releases happen only when a human merges the release PR.
