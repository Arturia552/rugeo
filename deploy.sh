#!/usr/bin/env bash
set -euo pipefail

caller_dir=$PWD
cd -- "$(dirname -- "$0")"
for file in config.toml docker-compose.yml; do
  if [[ -L $file || ( -e $file && ! -f $file ) ]]; then
    echo "$file 必须是部署目录中的普通文件。" >&2
    exit 1
  fi
done
docker compose version >/dev/null

shopt -s nullglob
archives=(rugeo-v*-linux-amd64.tar.gz)
if (( $# > 0 )); then
  archives=("$@")
  if [[ $1 != /* ]]; then
    archives[0]="$caller_dir/$1"
  fi
fi

if (( ${#archives[@]} > 1 )); then
  echo "找到多个发布包，请用 bash deploy.sh <发布包路径> 指定一个。" >&2
  exit 1
elif (( ${#archives[@]} == 1 )); then
  filename=${archives[0]##*/}
  if [[ $filename != rugeo-v*-linux-amd64.tar.gz ]]; then
    echo "请使用原始发布包文件名 rugeo-v*-linux-amd64.tar.gz。" >&2
    exit 1
  fi
  version=${filename#rugeo-}
  docker load -i "${archives[0]}"
  docker tag "rugeo:${version%-linux-amd64.tar.gz}" rugeo:latest
elif ! docker image inspect rugeo:latest >/dev/null 2>&1; then
  if [[ ! -f Dockerfile ]]; then
    echo "找不到 rugeo:latest，请将镜像发布包放在脚本所在目录。" >&2
    exit 1
  fi
  docker build -t rugeo:latest .
fi

if [[ ! -s config.toml ]]; then
  (
    cid=$(docker create rugeo:latest)
    trap 'docker rm -v "$cid" >/dev/null' EXIT
    docker cp "$cid:/app/config.toml" ./config.toml
  )
fi

if [[ ! -e docker-compose.yml ]]; then
  cat > docker-compose.yml <<'EOF'
services:
  rugeo:
    image: rugeo:latest
    pull_policy: never
    restart: unless-stopped
    ports:
      - "8211:8080"
    volumes:
      - type: bind
        source: ./config.toml
        target: /app/config.toml
        read_only: true
        bind:
          create_host_path: false
EOF
fi

docker compose -f docker-compose.yml up -d --no-deps rugeo
docker compose -f docker-compose.yml ps rugeo
