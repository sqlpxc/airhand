#!/usr/bin/env bash
# Shared by mobile checks (one ABI) and release builds (all three).
set -euo pipefail
cargo install cargo-ndk --version 4.1.2 --locked
"$ANDROID_HOME/cmdline-tools/latest/bin/sdkmanager" --install \
  "platforms;android-36.1" "build-tools;36.0.0" "ndk;27.2.12479018" > /dev/null

# Resolve plugins before the actual build. Retry transient downloads only,
# never a test failure, native compilation or APK signing.
cd android
log="$RUNNER_TEMP/gradle-plugins.log"
retry_args=()
for delay in 0 10 30; do
  if (( delay > 0 )); then
    echo "::notice::Retrying Gradle plugin resolution in ${delay}s"
    sleep "$delay"
  fi
  if ./gradlew help --console=plain "${retry_args[@]}" 2>&1 | tee "$log"; then
    exit 0
  fi
  grep -Eiq "could not resolve plugin artifact|could not (GET|HEAD) '?https?://|(connect|read) timed out" "$log" || exit 1
  retry_args=(--refresh-dependencies --info)
done
exit 1
