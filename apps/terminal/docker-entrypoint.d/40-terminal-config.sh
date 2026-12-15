#!/bin/sh
envsubst '${BRAND_URL} ${CABINET_ORIGIN} ${INSTRUMENT_ICONS}' < /config.js.template > /usr/share/nginx/html/config.js
