# build.sh builds the static program that this copies.
FROM alpine:3.25
COPY minobserve-server /
# build.sh makes this empty directory, since a new volume gets its owner
COPY --chown=10001:10001 data /data
USER 10001:10001
ENV MINOBSERVE_DATA_DIR=/data
VOLUME /data
EXPOSE 5080
CMD ["/minobserve-server"]
