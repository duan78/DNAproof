# syntax=docker/dockerfile:1
# Serveur web et ligne de commande d'archivage de fichiers en ADN.
#
#     docker build -t adn .
#     docker run --rm -p 8080:8080 -v adn-uploads:/app/uploads adn
#     docker run --rm --entrypoint adn adn encode --input /data/fichier.txt --output /data/fichier.fasta

# ─── Builder ─────────────────────────────────────────────────────────────────
# La version minimale prise en charge par le projet (`rust-version` du workspace) : une image
# qui construit prouve que cette version suffit.
FROM rust:1.94-slim AS builder

WORKDIR /build

# Manifestes, verrou et sources : le verrou est suivi dans le dépôt, et la construction s'y
# tient.
COPY Cargo.toml Cargo.lock ./
COPY crates/ ./crates/

# Le registre des dépendances et les artefacts de compilation vivent dans des caches de
# BuildKit, pas dans les couches de l'image : une retouche du code ne recompile que le dépôt,
# les dépendances restent faites. (La copie des sources à elle seule invalidait la couche
# précédente : tout était recompilé à chaque changement.)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked -p adn-cli -p adn-web \
    && cp target/release/adn target/release/adn-web /usr/local/bin/

# ─── Runtime ─────────────────────────────────────────────────────────────────
# Ni OpenSSL ni base : SQLite est compilé dans l'exécutable, et le serveur ne parle pas TLS
# (c'est le rôle d'un proxy).
FROM debian:bookworm-slim

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Utilisateur sans privilèges.
RUN useradd --system --create-home --shell /usr/sbin/nologin adn

WORKDIR /app

# Sortis du cache par l'étape de construction : un montage de cache ne fait pas partie de la
# couche, et cette étape n'y verrait rien.
COPY --from=builder /usr/local/bin/adn /usr/local/bin/adn-web /usr/local/bin/

# Pages, fichiers statiques et configuration.
COPY crates/web/templates/ ./templates/
COPY crates/web/static/ ./static/
COPY config.toml ./

# Dossier des résultats, accessible à l'utilisateur du serveur.
RUN mkdir -p /app/uploads && chown -R adn:adn /app
USER adn

# `config.toml` n'écoute que sur la boucle locale, ce qui protège un serveur lancé sur son
# poste ; dans un conteneur, il faut écouter sur toutes les interfaces pour être joignable.
ENV ADN_SERVER__HOST=0.0.0.0

EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/health || exit 1

ENTRYPOINT ["adn-web"]
