# build.sh builds the static program that this copies.
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e
# It runs as root, since most logs can only be read by root.
COPY minobserve-agent /
COPY licenses-agent /licenses
ENV MINOBSERVE_DATA_DIR=/data
VOLUME /data
CMD ["/minobserve-agent"]
