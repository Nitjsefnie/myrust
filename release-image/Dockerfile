# What a release is built in: glibc 2.28, as in the packages of MySQL for any Linux. cargo takes the compiler from rust-toolchain.toml.
FROM almalinux:8@sha256:768bedc30fe0a536adb0a65d2eddb7caad364e514fbddd0ae9e026975f590342
RUN dnf -y install gcc \
 && curl -fsSLo /usr/local/bin/rustup-init https://static.rust-lang.org/rustup/archive/1.29.4/x86_64-unknown-linux-gnu/rustup-init \
 && echo "dd881cd289f588cae10e098b675fe77e2dc66cba7246a2ef2381f33a0f363c13  /usr/local/bin/rustup-init" | sha256sum -c - \
 && chmod +x /usr/local/bin/rustup-init \
 && rustup-init -y --no-modify-path --default-toolchain none
ENV PATH=/root/.cargo/bin:$PATH
WORKDIR /src
