FROM ubuntu:24.04
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        mysql-client-core-8.0 mysql-server-core-8.0 python3 \
    && rm -rf /var/lib/apt/lists/*

# Private writable datadirs live only in the disposable container layer.
USER nobody
RUN mkdir -p /tmp/restore/target/debug
WORKDIR /tmp/restore
CMD ["python3", "-u", "resume.py"]
