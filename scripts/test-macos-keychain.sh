#!/bin/bash
# Regression tests for macOS security(1) keychain output formatting.
set -euo pipefail
cd "$(dirname "$0")/.."
TMP_TEST="$(mktemp -d)"
trap 'rm -rf "$TMP_TEST"' EXIT
mkdir -p "$TMP_TEST/bin" "$TMP_TEST/empty-home"
cat > "$TMP_TEST/bin/security" <<'MOCK'
#!/bin/bash
case "$1" in
  default-keychain) printf '    "%s"   \n' "${KVM_TEST_DEFAULT:-/not/a/keychain}";;
  list-keychains)   printf '  "%s"\n' "${KVM_TEST_LIST:-/not/a/keychain}";;
  show-keychain-info)
    [[ -f "$2" && "$2" != "${KVM_TEST_INVALID_KEYCHAIN:-}" ]] ;;
  find-identity)
    if [[ -n "${KVM_TEST_IDENTITY:-}" ]];then
      printf '  1) %s "kvm Local Code Signing"\n' "$KVM_TEST_IDENTITY"
      exit 0
    fi
    printf '  0 valid identities found\n' ;;
  *) exit 2;;
esac
MOCK
chmod +x "$TMP_TEST/bin/security"
KEYCHAIN="$TMP_TEST/测试 login keychain.keychain-db"
INVALID="$TMP_TEST/stale.keychain-db"
: > "$KEYCHAIN"
: > "$INVALID"
installer="scripts/macos-local-sign-install.sh"
run(){
  env HOME="$TMP_TEST/empty-home" PATH="$TMP_TEST/bin:$PATH" \
    /bin/bash "$installer" --check-keychain
}
# Default keychain: indentation, quotation marks, Unicode and spaces.
out="$(KVM_TEST_DEFAULT="$KEYCHAIN" run 2>&1)"
[[ "$out" == "kvm: Usable user keychain: $KEYCHAIN" ]]
# Invalid default: fall back to the valid search-list entry.
out="$(KVM_TEST_DEFAULT="$INVALID" KVM_TEST_INVALID_KEYCHAIN="$INVALID" KVM_TEST_LIST="$KEYCHAIN" run 2>&1)"
[[ "$out" == "kvm: Usable user keychain: $KEYCHAIN" ]]
# Explicit keychain selection succeeds and rejects a missing file instead
# of silently importing a signing key somewhere else.
out="$(KVM_KEYCHAIN_PATH="$KEYCHAIN" run 2>&1)"
[[ "$out" == "kvm: Usable user keychain: $KEYCHAIN" ]]
if KVM_KEYCHAIN_PATH="$TMP_TEST/does-not-exist" run >/dev/null 2>&1;then
  echo "Invalid explicit keychain must be rejected" >&2
  exit 1
fi
if KVM_TEST_IDENTITY=0123456789ABCDEF0123456789ABCDEF01234567 \
   KVM_KEYCHAIN_PATH="$TMP_TEST/missing" run >/dev/null 2>&1;then
  echo "A global identity must not mask a missing explicit keychain" >&2
  exit 1
fi
if KVM_TEST_IDENTITY=invalid run >/dev/null 2>&1;then
  echo "Malformed identity must fail preflight before the app exits" >&2
  exit 1
fi
if KVM_TEST_DEFAULT="$TMP_TEST/missing" KVM_TEST_LIST="$TMP_TEST/absent" \
  run >/dev/null 2>&1;then
  echo "Missing user keychain must be rejected" >&2
  exit 1
fi
# A regression assertion for the old empty-array expansion: a valid keychain
# with no signing identity must still pass preflight without a nounset error.
out="$(KVM_TEST_DEFAULT="$KEYCHAIN" run 2>&1)"
[[ "$out" == "kvm: Usable user keychain: $KEYCHAIN" ]]
if printf '%s' "$out" | grep -q 'unbound variable';then
  echo "Empty keychain list must not abort under set -u" >&2
  exit 1
fi
# Signing a staged build must not touch /Applications or require kvm to quit.
app="$TMP_TEST/local build/kvm.app"
mkdir -p "$app/Contents/MacOS"
cp /usr/bin/true "$app/Contents/MacOS/kvm"
/usr/libexec/PlistBuddy -c 'Add :CFBundleIdentifier string dev.heavenknows.kvm' \
  "$app/Contents/Info.plist" >/dev/null
cat > "$TMP_TEST/bin/codesign" <<'MOCK'
#!/bin/bash
set -eu
req="identifier \"dev.heavenknows.kvm\" and certificate leaf = H\"$KVM_TEST_IDENTITY\""
case "$1" in
  --force)
    [[ "$2" == --sign && "$3" == "$KVM_TEST_IDENTITY" && "$5" == -r &&
       "$6" == "=designated => $req" && "$7" == "$KVM_TEST_APP" ]]
    touch "$KVM_TEST_APP/signed" ;;
  --verify)
    [[ "$2" == --strict && "$3" == "-R=$req" && "$4" == "$KVM_TEST_APP" ]] ;;
  -d) printf 'designated => %s\n' "$req" >&2 ;;
  *) exit 1 ;;
esac
MOCK
chmod +x "$TMP_TEST/bin/codesign"
sign_test(){
  env HOME="$TMP_TEST/empty-home" PATH="$TMP_TEST/bin:$PATH" KVM_TEST_DEFAULT="$KEYCHAIN" \
    KVM_TEST_IDENTITY="$1" KVM_TEST_APP="$app" /bin/bash "$installer" --sign-only "$app"
}
if sign_test "" >/dev/null 2>&1 || sign_test "invalid" >/dev/null 2>&1;then
  echo "Missing or invalid identity must stop the build" >&2
  exit 1
fi
[[ ! -e "$app/signed" ]]
sign_test 0123456789ABCDEF0123456789ABCDEF01234567
[[ -f "$app/signed" ]]
echo "Mac keychain and local signing regression tests passed."
