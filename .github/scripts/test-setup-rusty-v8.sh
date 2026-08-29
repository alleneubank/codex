#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
setup_script="${repo_root}/.github/scripts/setup-rusty-v8.sh"
test_root="$(mktemp -d)"
trap 'rm -rf "${test_root}"' EXIT

fail() {
  echo "$*" >&2
  exit 1
}

hash_file() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

file_mtimes() {
  if [[ "$(uname -s)" == Darwin ]]; then
    stat -f '%m' "$@"
  else
    stat -c '%Y' "$@"
  fi
}

target="x86_64-unknown-linux-gnu"
# shellcheck source=.github/scripts/fork-python.sh
source "${repo_root}/.github/scripts/fork-python.sh"
python_bin="$(fork_python_bin)"
version="$("${python_bin}" "${repo_root}/.github/scripts/rusty_v8_bazel.py" resolved-v8-crate-version)"
release_tag="rusty-v8-v${version}"
profile="ptrcomp_sandbox_release"
archive_name="librusty_v8_${profile}_${target}.a.gz"
binding_name="src_binding_${profile}_${target}.rs"
checksums_name="rusty_v8_${profile}_${target}.sha256"
fixture_dir="${test_root}/fixtures"
bad_fixture_dir="${test_root}/bad-fixtures"
workspace_root="${test_root}/workspace"
fake_bin="${test_root}/bin"
curl_log="${test_root}/curl.log"
runner_temp="${test_root}/runner-temp"
bad_curl_log="${test_root}/bad-curl.log"
mkdir -p "${fixture_dir}" "${bad_fixture_dir}" "${fake_bin}" "${runner_temp}"
mkdir -p "${workspace_root}/.github/scripts" "${workspace_root}/codex-rs" "${workspace_root}/third_party/v8"
for support_file in fork-python.sh rusty_v8_bazel.py rusty_v8_module_bazel.py run_bazel.py; do
  cp "${repo_root}/.github/scripts/${support_file}" "${workspace_root}/.github/scripts/${support_file}"
done
cp "${repo_root}/codex-rs/Cargo.lock" "${workspace_root}/codex-rs/Cargo.lock"

printf 'archive fixture\n' >"${fixture_dir}/${archive_name}"
printf 'binding fixture\n' >"${fixture_dir}/${binding_name}"
printf '%s  %s\n%s  %s\n' \
  "$(hash_file "${fixture_dir}/${archive_name}")" \
  "${archive_name}" \
  "$(hash_file "${fixture_dir}/${binding_name}")" \
  "${binding_name}" >"${fixture_dir}/${checksums_name}"
trusted_checksums="${workspace_root}/third_party/v8/rusty_v8_${version//./_}_release_manifests.sha256"
printf '%s  %s\n' "$(hash_file "${fixture_dir}/${checksums_name}")" "${checksums_name}" >"${trusted_checksums}"
cp "${fixture_dir}/${archive_name}" "${bad_fixture_dir}/${archive_name}"
cp "${fixture_dir}/${binding_name}" "${bad_fixture_dir}/${binding_name}"
printf 'untrusted manifest\n' >"${bad_fixture_dir}/${checksums_name}"

cat >"${fake_bin}/curl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail

output=""
url=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    -o)
      output="${2:?curl -o requires a path}"
      shift 2
      ;;
    -*)
      shift
      ;;
    *)
      url="$1"
      shift
      ;;
  esac
done
[[ -n "${output}" && -n "${url}" ]]
[[ "${url}" =~ \?cache_bust=[0-9]+$ ]]
asset_url="${url%%\?*}"
name="${asset_url##*/}"
cp "${FAKE_CURL_SOURCE}/${name}" "${output}"
printf '%s\n' "${name}" >>"${FAKE_CURL_LOG}"
EOF
chmod +x "${fake_bin}/curl"
export FAKE_CURL_SOURCE="${fixture_dir}"
export FAKE_CURL_LOG="${curl_log}"

run_setup() {
  local github_env="$1"
  : >"${github_env}"
  FAKE_CURL_SOURCE="${FAKE_CURL_SOURCE}" \
    FAKE_CURL_LOG="${FAKE_CURL_LOG}" \
    PATH="${fake_bin}:${PATH}" \
    GITHUB_WORKSPACE="${workspace_root}" \
    GITHUB_ENV="${github_env}" \
    RUNNER_TEMP="${runner_temp}" \
    bash "${setup_script}" "${target}" >/dev/null
}

first_env="${test_root}/first.env"
run_setup "${first_env}"
binding_dir="${runner_temp}/rusty_v8/${release_tag}/${target}"
for name in "${archive_name}" "${binding_name}" "${checksums_name}"; do
  [[ -f "${binding_dir}/${name}" ]] || fail "missing version-addressed cached input: ${name}"
  touch -t 200001010000 "${binding_dir}/${name}"
done
[[ "$(wc -l <"${curl_log}" | tr -d ' ')" == "3" ]] ||
  fail "cache miss did not download exactly three inputs"

before_mtimes="$(file_mtimes "${binding_dir}"/*)"
second_env="${test_root}/second.env"
run_setup "${second_env}"
after_mtimes="$(file_mtimes "${binding_dir}"/*)"
[[ "$(wc -l <"${curl_log}" | tr -d ' ')" == "3" ]] ||
  fail "valid cache hit performed another download"
[[ "${after_mtimes}" == "${before_mtimes}" ]] || fail "valid cache hit changed cached input mtimes"
grep -Fqx "RUSTY_V8_ARCHIVE=${binding_dir}/${archive_name}" "${second_env}" ||
  fail "cache hit exported the wrong archive path"
grep -Fqx "RUSTY_V8_SRC_BINDING_PATH=${binding_dir}/${binding_name}" "${second_env}" ||
  fail "cache hit exported the wrong binding path"

printf 'corrupted archive\n' >"${binding_dir}/${archive_name}"
third_env="${test_root}/third.env"
run_setup "${third_env}"
[[ "$(wc -l <"${curl_log}" | tr -d ' ')" == "6" ]] ||
  fail "invalid cache did not refresh all three inputs"
(
  cd "${binding_dir}"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "${checksums_name}" >/dev/null
  else
    shasum -a 256 -c "${checksums_name}" >/dev/null
  fi
) || fail "refreshed cache did not pass checksum verification"

runner_temp="${test_root}/runner-temp-bad"
export FAKE_CURL_SOURCE="${bad_fixture_dir}"
export FAKE_CURL_LOG="${bad_curl_log}"
if run_setup "${test_root}/bad.env" 2>"${test_root}/bad-error.log"; then
  fail "untrusted checksum manifest was accepted"
fi
[[ "$(wc -l <"${bad_curl_log}" | tr -d ' ')" == "1" ]] ||
  fail "untrusted manifest downloaded payloads before verification"
grep -Fq "trusted checksum manifest mismatch" "${test_root}/bad-error.log" ||
  fail "untrusted manifest failure was not actionable"

echo "rusty_v8 setup cache contract passed"
