# The machine every mysql-test run happens on, for MySQL itself and for myrust: the denominator and the score need the same setup.
FROM debian:trixie-slim@sha256:faa19aad47c2bab02ff384beff2e98af8a452d6a089015a639b502e123d48979
RUN apt-get update \
 && apt-get install -y --no-install-recommends perl libjson-perl libaio1t64 libncurses6 libtinfo6 libnuma1 \
      libssl3t64 openssl zip unzip bzip2 xz-utils lz4 zstd python3 libexpect-perl libsys-meminfo-perl procps lsof iproute2 psmisc tzdata locales ca-certificates curl \
 && ln -s libaio.so.1t64 /usr/lib/x86_64-linux-gnu/libaio.so.1 \
 && sed -i 's/^# *\(en_US.UTF-8\)/\1/' /etc/locale.gen && locale-gen \
 && rm -rf /var/lib/apt/lists/* \
 && useradd -m -u 1000 mysql
# What the load generator of the suite innodb_stress talks to the server with.
ADD --checksum=sha256:af80b1e7179d5c2d983cf62470ad9b134a7e9ef05cf31108ae587f15873530cc \
    https://files.pythonhosted.org/packages/38/55/4ebb602d270108ea6e81ccdfe4aa0a511fedffdc3ef6c193ac9ff76402fe/mysql_connector_python-9.7.0-py2.py3-none-any.whl /tmp/connector.zip
RUN unzip -q /tmp/connector.zip -d /usr/lib/python3/dist-packages && rm /tmp/connector.zip
USER mysql
ENV LANG=en_US.UTF-8
