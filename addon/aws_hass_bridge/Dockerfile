ARG BUILD_FROM
FROM $BUILD_FROM
ARG BUILD_ARCH

COPY aws-hass-bridge-${BUILD_ARCH} /usr/bin/aws-hass-bridge
COPY integration /opt/integration
COPY lambda.zip /opt/lambda.zip
COPY run.sh /run.sh
RUN chmod +x /usr/bin/aws-hass-bridge /run.sh

CMD ["/run.sh"]
