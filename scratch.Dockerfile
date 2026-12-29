# Scratch image: stock Postgres plus plpgsql_check (function analysis) and
# pgvector (needed by the acme-db sample). PG_MAJOR is set by the base image.
ARG PG=16
FROM postgres:${PG}
RUN apt-get update \
 && apt-get install -y --no-install-recommends \
      postgresql-${PG_MAJOR}-plpgsql-check postgresql-${PG_MAJOR}-pgvector \
 && rm -rf /var/lib/apt/lists/* \
 && cd /usr/share/postgresql/${PG_MAJOR}/extension \
 && test -f plpgsql_check.control && test -f vector.control \
 && echo 'trusted = true' | tee -a plpgsql_check.control vector.control
