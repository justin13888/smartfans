# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.0](https://github.com/justin13888/smartfans/releases/tag/v0.1.0) - 2026-12-20

### Added

- *(tui)* do not call it good while a fan stands still
- *(tui)* edit the configuration in your own editor
- *(tui)* list what works, what does not, and what happened
- *(tui)* show how well the fans are tuned, and why
- *(tui)* show one fan group from the readings to the fans
- *(testkit)* simulate a PC for the demo and for tests
- *(tuning)* show what a self-tuner would do
- *(tuning)* [**breaking**] measure which fans cool which parts
- *(tuning)* measure whether the settings suit the machine
- *(ctl)* say whether all is well, and speak up when it is not
- *(ipc)* [**breaking**] stream every tick over a versioned protocol
- *(config)* [**breaking**] list what each fan group cools
- *(health)* keep track of everything that is wrong
- *(actuator)* support chips that answer late, such as the nct6687
- *(tui)* tidy the monitor view and render it to SVG
- *(telemetry)* export Prometheus metrics
- *(daemon)* add check-config
- *(daemon)* add observe mode
- *(actuator)* verify PWM writes keep taking effect
- *(daemon)* add the failsafe subcommand and ExecStopPost hook
- *(safety)* [**breaking**] latch full speed on every failure
- *(daemon)* wait for late hardware and rediscover sensors
- *(sensor)* detect stuck sensors by time
- *(sensor)* read limits and faults, and poll only configured sensors
- *(hwmon)* [**breaking**] add one typed hwmon layer with stable device IDs
- *(daemon)* characterization mode + TUI correlation view
- systemd unit, golden + e2e tests, and docs
- *(tui)* terminal UI and smartfans-tui binary
- *(smartfansctl)* CLI client
- *(smartfansd)* daemon entry point and startup sequence
- *(daemon)* control loop, supervisor, and lifecycle wiring
- *(safety)* watchdog monitor and escalation logic
- *(ipc)* Unix-socket protocol, server, and client
- *(telemetry)* ring buffer and rotating CSV writer
- *(control)* hysteresis, slew, dwell filters and Controller
- *(config)* TOML schema, validation, and hot-reload
- *(control)* response curve evaluation
- *(actuator)* PWM ownership and Actuator implementations
- *(sensor)* hwmon discovery and SensorSource implementations

### Changed

- *(tui)* [**breaking**] never show old data as if it were live
- *(daemon)* run on two worker threads
- [**breaking**] rename fanctld paths and group to smartfans

### Fixed

- name the sensor and the socket in the journal
- do not promise a pin while every fan is at full speed
- *(safety)* report every fault, and notice a dead tachometer
- *(control)* average sensors so that spikes do not move the fans
- *(control)* finish a ramp before dwelling
- *(rpm)* install the example configuration even without documentation
- *(tui)* quit without waiting for another key
- *(systemd)* stop the sandbox killing the daemon at start-up
- *(systemd)* harden the unit and let the group use the socket
- *(ipc)* limit what clients can change
- *(daemon)* apply reloads to safety and validate against hardware
- *(daemon)* fail safe on start-up errors and tolerate telemetry faults
- *(actuator)* keep firmware modes across crashes and verify restores
- *(config)* reject unsafe floors, NaN, duplicates and intervals
