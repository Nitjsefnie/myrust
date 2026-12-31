# The machine every mysql-test run happens on, for MySQL itself and for myrust: the denominator and the score need the same setup.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
 && apt-get install -y --no-install-recommends perl libjson-perl libaio1t64 libncurses6 libtinfo6 libnuma1 \
      libssl3t64 openssl zip unzip bzip2 xz-utils lz4 zstd procps lsof iproute2 psmisc tzdata locales ca-certificates curl \
 && ln -s libaio.so.1t64 /usr/lib/x86_64-linux-gnu/libaio.so.1 \
 && sed -i 's/^# *\(en_US.UTF-8\)/\1/' /etc/locale.gen && locale-gen \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -u 1000 mysql
USER mysql
ENV LANG=en_US.UTF-8
