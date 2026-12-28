FROM ubuntu:24.04 AS build
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates clang curl git lld
WORKDIR /build
COPY fetch-blood.sh fetch-grammars.sh ./
RUN ./fetch-blood.sh && ./fetch-grammars.sh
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
