use crate::support::{init_cost_repo, layr_bin};
use layr_testkit::{assert_cost, cost};

#[test]
fn contract() {
    cost::net_contract(|sb| {
        let main = init_cost_repo(sb);
        let store = sb.home().join("aws-s3-store");
        sb.shim_script(
            "aws",
            &format!(
                r#"#!/bin/sh
set -eu
STORE="{}"
case "${{1:-}}" in
  configure) exit 1 ;;
  s3api)
    sub="$2"; shift 2
    bucket=""; key=""; body=""; if_match=""; if_none_match=""; out_file=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --bucket) bucket="$2"; shift 2 ;;
        --key) key="$2"; shift 2 ;;
        --body) body="$2"; shift 2 ;;
        --if-match) if_match="$2"; shift 2 ;;
        --if-none-match) if_none_match="$2"; shift 2 ;;
        *) out_file="$1"; shift ;;
      esac
    done
    f="$STORE/$bucket/$key"
    case "$sub" in
      head-object) [ -f "$f" ] ;;
      get-object)
        if [ ! -f "$f" ]; then echo "An error occurred (NoSuchKey)" >&2; exit 254; fi
        cp "$f" "$out_file"
        printf '{{"ETag":"\"%s\""}}\n' "$(wc -c < "$f" | tr -d ' ')" ;;
      put-object)
        if [ "$if_none_match" = "*" ] && [ -f "$f" ]; then echo "PreconditionFailed (412)" >&2; exit 254; fi
        if [ -n "$if_match" ]; then
          [ -f "$f" ] && cur="\"$(wc -c < "$f" | tr -d ' ')\"" || cur=""
          if [ "$cur" != "$if_match" ]; then echo "PreconditionFailed (412)" >&2; exit 254; fi
        fi
        mkdir -p "$(dirname "$f")"; cp "$body" "$f" ;;
      *) exit 1 ;;
    esac ;;
  s3)
    shift 2
    while [ "${{1:-}}" = "--only-show-errors" ]; do shift; done
    src="$1"; dst="$2"
    case "$src" in
      s3://*) f="$STORE/${{src#s3://}}"; [ -f "$f" ] && cp "$f" "$dst" ;;
      *) f="$STORE/${{dst#s3://}}"; mkdir -p "$(dirname "$f")"; cp "$src" "$f" ;;
    esac ;;
  *) exit 1 ;;
esac
"#,
                store.display()
            ),
        )
        .unwrap();
        sb.layr(layr_bin(), Some(&main), ["trust", "remote", "add", "s3cli", "s3://b/p"]).ok().unwrap();
        let (_, c) = sb.layr(layr_bin(), Some(&main), ["push", "s3cli"]).measure().unwrap();
        assert_cost!(c, { NetRequests >= 1, NetRequests <= 17, NetBytesSent >= 64 });
    });
}
