# build.sh builds the static program that this copies.
FROM alpine:3.25
COPY minobserve-agent /
ENV MINOBSERVE_DATA_DIR=/data
VOLUME /data
CMD ["/minobserve-agent"]
