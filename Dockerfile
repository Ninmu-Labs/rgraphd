FROM ubuntu:24.04 AS build
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang curl git lld
# The installer checks the toolchain against the checksums of its release.
RUN curl -fsSLo /tmp/install.sh https://raw.githubusercontent.com/anomalyco/blood/eec87c7c41066a7962c51a349c190f0d2c645cfa/tools/install/install.sh && \
    echo "274a4dcb8b763c0f565110f77aa764f26b1d46dd071cbed569ecf195ede8adb3  /tmp/install.sh" | sha256sum -c --quiet && \
    sh /tmp/install.sh --version 0.0.25
WORKDIR /build
COPY fetch-grammars.sh ./
RUN ./fetch-grammars.sh
COPY package.blood package.lock ./
RUN /root/.blood/bin/blood pkg fetch
COPY c ./c
COPY vendor-blood ./vendor-blood
COPY src ./src
RUN /root/.blood/bin/blood build . -o /rgraphd --opt 3 --lto thin

FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends curl && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --uid 10001 --no-create-home rgraphd && \
    install -d -o rgraphd -g rgraphd /cache /repos
COPY --from=build /rgraphd /usr/local/bin/rgraphd
USER 10001
ENV RGRAPHD_REPOS_ROOT=/repos RGRAPHD_CACHE_DIR=/cache RGRAPHD_LISTEN=0.0.0.0:4200
EXPOSE 4200
HEALTHCHECK CMD curl --fail --silent http://127.0.0.1:4200/healthz || exit 1
ENTRYPOINT ["/usr/local/bin/rgraphd"]
CMD ["serve-bare"]
