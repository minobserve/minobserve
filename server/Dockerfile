# build.sh builds the static program that this copies.
FROM alpine:3.25@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e
COPY minobserve-server /
COPY licenses-server /licenses
# build.sh makes this empty directory, since a new volume gets its owner
COPY --chown=10001:10001 data /data
USER 10001:10001
ENV MINOBSERVE_DATA_DIR=/data
VOLUME /data
EXPOSE 5080
CMD ["/minobserve-server"]
