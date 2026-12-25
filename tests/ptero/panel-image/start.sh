#!/bin/sh
set -e
cd /app
until mariadb-admin --skip-ssl ping -h"$DB_HOST" -u"$DB_USERNAME" -p"$DB_PASSWORD" --silent; do sleep 1; done
php artisan migrate --force --seed
chown -R www-data:www-data storage bootstrap; touch storage/ready
runuser -u www-data -- php artisan queue:work --queue=high,standard,low --sleep=1 --tries=3 &
(while :; do runuser -u www-data -- php artisan schedule:run >/dev/null 2>&1; sleep 60; done) &
echo "clear_env = no" >> /etc/php/8.3/fpm/pool.d/www.conf
php-fpm8.3 -D
exec nginx -g 'daemon off;'
