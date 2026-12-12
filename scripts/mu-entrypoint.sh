#!/bin/bash
# Container entrypoint for game-mu CLONE_NEWNET Pod (mu-mysql/mu-secure/mu-login/mu-game/mu-web).
# Renders secret-backed runtime configs strictly into ephemeral /run/mu-work (mode 0600, zero env leaks).
set -euo pipefail

wait_tcp() {
  local port="$1"
  local i
  for ((i=1; i<=90; i++)); do
    if (exec 3<>"/dev/tcp/127.0.0.1/${port}") 2>/dev/null; then
      exec 3>&-
      return 0
    fi
    sleep 1
  done
  echo "ERROR: timed out waiting for 127.0.0.1:${port}" >&2
  return 1
}

read_secret() {
  tr -d '\r\n' < "$1"
}

run_mysql() {
  mkdir -p /run/mu-work/mysql
  cat > /run/mu-work/mysql/my.cnf <<'CNF'
[client]
port=3308
socket=/run/mu-work/mysql/mysql.sock
default-character-set=utf8

[mysqld]
port=3308
bind-address=0.0.0.0
basedir=/opt/mu-mysql55
datadir=/srv/mu/mysql55-data
socket=/run/mu-work/mysql/mysql.sock
character-set-server=utf8
default-storage-engine=MyISAM
lower_case_table_names=1
sql-mode="NO_AUTO_CREATE_USER,NO_ENGINE_SUBSTITUTION"
max_connections=512
query_cache_size=0
table_cache=256
tmp_table_size=18M
thread_cache_size=8
key_buffer_size=25M
read_buffer_size=64K
read_rnd_buffer_size=256K
sort_buffer_size=256K
innodb_buffer_pool_size=512M
innodb_log_file_size=25165824
innodb_log_files_in_group=2
log-error=/srv/mu/mysql55-logs/mysqld.err
pid-file=/run/mu-work/mysql/mysqld.pid
user=root
skip-name-resolve
performance_schema=0
CNF
  exec /opt/mu-mysql55/bin/mysqld --defaults-file=/run/mu-work/mysql/my.cnf
}

run_secure() {
  mkdir -p /run/mu-work/843
  cd /run/mu-work/843
  ln -sfn /srv/mu/muserver/843/secure.jar ./secure.jar
  ln -sfn /srv/mu/muserver/843/secure_lib ./secure_lib
  ln -sfn /srv/mu/gclog-843 ./gclog
  exec /usr/lib/jvm/java-8-openjdk-amd64/bin/java -server -Xss1024K \
    -Djava.util.Arrays.useLegacyMergeSort=true -XX:+DisableExplicitGC \
    -Djxl.nowarnings=true -Xms256M -Xmx512M -jar secure.jar
}

render_pool() {
  local name="$1" db="$2" user="$3" pass="$4" max_active="$5" evict="$6"
  cat <<XML
  <pool name="${name}">
    <property name="name" value="${name}"/>
    <property name="url" value="jdbc:mysql://127.0.0.1:3308/${db}?useUnicode=true&amp;characterEncoding=UTF-8&amp;rewriteBatchedStatements=true"/>
    <property name="username" value="${user}"/>
    <property name="password" value="${pass}"/>
    <property name="initialSize" value="1"/>
    <property name="minIdle" value="1"/>
    <property name="maxActive" value="${max_active}"/>
    <property name="maxWait" value="60000"/>
    <property name="timeBetweenEvictionRunsMillis" value="60000"/>
    <property name="minEvictableIdleTimeMillis" value="${evict}"/>
    <property name="validationQuery" value="SELECT 'x'"/>
    <property name="testWhileIdle" value="true"/>
    <property name="testOnBorrow" value="false"/>
    <property name="testOnReturn" value="false"/>
    <property name="poolPreparedStatements" value="true"/>
    <property name="maxPoolPreparedStatementPerConnectionSize" value="100"/>
    <property name="filters" value="stat"/>
  </pool>
XML
}

run_login() {
  wait_tcp 3308
  sleep 1
  mkdir -p /run/mu-work/login/configs
  cd /run/mu-work/login
  ln -sfn /srv/mu/muserver/mulogin_7517/login.jar ./login.jar
  ln -sfn /srv/mu/muserver/mulogin_7517/muserver_lib ./muserver_lib
  ln -sfn /srv/mu/gclog-login ./gclog
  umask 077
  local db_pass login_key pay_key app_key cert_key
  db_pass="$(read_secret /run/secrets/mu/MU_LOGIN_DB_PASS)"
  login_key="$(read_secret /run/secrets/mu/MU_LOGIN_KEY)"
  pay_key="$(read_secret /run/secrets/mu/MU_PAY_KEY)"
  app_key="$(read_secret /run/secrets/mu/MU_APP_KEY)"
  cert_key="$(read_secret /run/secrets/mu/MU_CERT_KEY)"
  {
    printf "<?xml version='1.0' encoding='utf-8'?>\n<root>\n"
    render_pool user muuser mulogin "$db_pass" 50 300000
    render_pool globallog mugloballog mulogin "$db_pass" 10 300000
    printf "</root>\n"
  } > configs/globalpool.xml
  cat > configs/login.xml <<XML
<?xml version='1.0' encoding='utf-8'?>
<global>
  <login parser="6" port="7517" gameid="54" platformid="6" gamename="生命之光" isFcm="false" defaultServer="10"/>
  <key>
    <login>${login_key}</login>
    <pay>${pay_key}</pay>
    <app>${app_key}</app>
    <cert>${cert_key}</cert>
    <gkey>yhqj</gkey>
    <apiId>12206</apiId>
  </key>
  <url>
    <game>http://mu.k3as.local/qj/gl/index.html</game>
    <test>http://mu.k3as.local/qj/gl/index.html</test>
    <home></home>
    <pay></pay>
    <client>http://mu.k3as.local/qj/gl</client>
  </url>
  <fcm value="false" url=""/>
</global>
XML
  exec /usr/lib/jvm/java-8-openjdk-amd64/bin/java -server -Xss1024K \
    -Djava.util.Arrays.useLegacyMergeSort=true -XX:+DisableExplicitGC \
    -Djxl.nowarnings=true -Xms512M -Xmx1024M -jar login.jar
}

run_game() {
  wait_tcp 3308
  wait_tcp 7517
  wait_tcp 9001
  sleep 2
  mkdir -p /run/mu-work/game/configs
  cd /run/mu-work/game
  ln -sfn /srv/mu/muserver/s1/muserver_01.jar ./muserver_01.jar
  ln -sfn /srv/mu/muserver/s1/muserver_lib ./muserver_lib
  ln -sfn /srv/mu/gclog-game ./gclog
  ln -sfn /srv/mu/muserver/s1/configs/game.xml ./configs/game.xml
  ln -sfn /srv/mu/muserver/s1/configs/log4j.xml ./configs/log4j.xml
  umask 077
  local db_pass
  db_pass="$(read_secret /run/secrets/mu/MU_GAME_DB_PASS)"
  {
    printf "<?xml version='1.0' encoding='utf-8'?>\n<root>\n"
    render_pool game mugame_0001 muserver "$db_pass" 50 180000
    render_pool log mulog muserver "$db_pass" 5 300000
    render_pool globalLog mugloballog muserver "$db_pass" 10 300000
    cat <<XML
  <pool name="global">
    <property name="url" value="jdbc:mysql://127.0.0.1:3308/muglobal?useUnicode=true&amp;characterEncoding=UTF-8&amp;rewriteBatchedStatements=true"/>
    <property name="username" value="muserver"/>
    <property name="password" value="${db_pass}"/>
  </pool>
</root>
XML
  } > configs/dbpool.xml
  exec /usr/lib/jvm/java-8-openjdk-amd64/bin/java -server -Xss1024K \
    -Djava.util.Arrays.useLegacyMergeSort=true -XX:+DisableExplicitGC \
    -Djxl.nowarnings=true -Xms1024M -Xmx2048M -jar muserver_01.jar
}

run_web() {
  wait_tcp 3308
  mkdir -p /run/mu-work/web
  umask 077
  {
    printf 'MU_BIND_ADDR=0.0.0.0:8083\n'
    printf 'MU_WS_BIND_ADDR=0.0.0.0:9999\n'
    printf 'MU_DB_HOST=127.0.0.1\n'
    printf 'MU_DB_PORT=3308\n'
    printf 'MU_DB_USER=%s\n' "$(read_secret /run/secrets/mu-web/MU_DB_USER)"
    printf 'MU_DB_PASSWORD=%s\n' "$(read_secret /run/secrets/mu-web/MU_DB_PASSWORD)"
    printf 'MU_DB_NAME=%s\n' "$(read_secret /run/secrets/mu-web/MU_DB_NAME)"
    printf 'MU_LOGIN_KEY=%s\n' "$(read_secret /run/secrets/mu-web/MU_LOGIN_KEY)"
    printf 'MU_SESSION_SECRET=%s\n' "$(read_secret /run/secrets/mu-web/MU_SESSION_SECRET)"
    printf 'MU_RECHARGE_KEY=%s\n' "$(read_secret /run/secrets/mu-web/MU_RECHARGE_KEY)"
    printf 'MU_AVATAR_UPLOAD_DIR=/srv/mu/web-uploads\n'
    printf 'MU_ADMIN_AUDIT_LOG=/srv/mu/web-logs/mu-web-admin-audit.jsonl\n'
    printf 'MU_LOG_FILTER=info,mu_http=info,mu_ws_bridge=info\n'
  } > /run/mu-work/web/mu_web.env
  exec env MU_ENV_FILE=/run/mu-work/web/mu_web.env /opt/mu-web-server/mu-web-server
}

case "${1:-}" in
  mysql) run_mysql ;;
  secure) run_secure ;;
  login) run_login ;;
  game) run_game ;;
  web) run_web ;;
  *) echo "Usage: $0 {mysql|secure|login|game|web}" >&2; exit 2 ;;
esac
