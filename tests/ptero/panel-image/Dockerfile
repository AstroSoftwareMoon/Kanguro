# Pterodactyl Panel for the test machine: the released code on Ubuntu's PHP.
FROM ubuntu:24.04
ENV DEBIAN_FRONTEND=noninteractive
RUN --mount=type=secret,id=ca,target=/ca.crt,mode=0444 sed -i 's,http://,https://,' /etc/apt/sources.list.d/ubuntu.sources && echo 'Acquire::https::CaInfo "/ca.crt";' > /etc/apt/apt.conf.d/99ca \
 && apt-get update -q && apt-get install -y -q --no-install-recommends ca-certificates curl unzip nginx mariadb-client composer \
    php8.3-cli php8.3-fpm php8.3-gd php8.3-mysql php8.3-mbstring php8.3-bcmath php8.3-xml php8.3-curl php8.3-zip php8.3-intl \
 && rm /etc/apt/apt.conf.d/99ca && apt-get clean && rm -rf /var/lib/apt/lists/*
COPY app /app
WORKDIR /app
RUN --mount=type=secret,id=ca,target=/etc/ssl/certs/ca-certificates.crt cp .env.example .env && mkdir -p bootstrap/cache storage/logs storage/framework/sessions storage/framework/views storage/framework/cache \
 && COMPOSER_ALLOW_SUPERUSER=1 composer install --no-dev --optimize-autoloader --no-interaction --no-progress && rm -f .env bootstrap/cache/*.php && chown -R www-data:www-data storage bootstrap
COPY nginx.conf /etc/nginx/sites-enabled/default
COPY --chmod=755 start.sh /start.sh
EXPOSE 80
CMD ["/start.sh"]
