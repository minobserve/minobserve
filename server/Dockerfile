# build.sh builds the static program that this copies.
FROM alpine:3.25
COPY minobserve-server /
ENV MINOBSERVE_DATA_DIR=/data
VOLUME /data
EXPOSE 5080
CMD ["/minobserve-server"]
