@echo off
rem Runs the unit tests (known_hosts matching, URL detection).
pushd "%~dp0" && cargo test --release --locked
set rc=%errorlevel%
popd
exit /b %rc%
