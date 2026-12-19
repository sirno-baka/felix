# TCC in Popug OS — smoke tests

Тесты компилятора TinyCC **внутри** Popug OS. Копируются в образ как
`/home/user/tcc/` (см. цель `tcc-bundle` в Makefile).

## Вручную в гостевой ОС

Загрузи образ (`make run` или свой QEMU), открой терминал/shell и:

```sh
cd /home/user/tcc

# базовый: stdio + crt0 + линковка
tcc hello.c -o hello
./hello            # => tcc-ok

# 64-битная арифметика: libgcc (__udivdi3) + newlib (%lld)
tcc bignum.c -o bignum
./bignum           # => mul=121932631112635269, udiv=366503875925

# многофайловая компиляция и линковка
tcc helper.c multi-main.c -o multi
./multi; echo rc=$?   # => rc=0

# коды возврата
./hello; echo rc=$?   # => rc=7
```

Нюанс шелла: `cmd > file` намеренно detach-ится (см. help шелла), поэтому
`$?` после такого конвейера — не код программы; для фоновых задач смотри
уведомление `[N] Done (<status>)`.

## Автоматически с хоста

Нужна запущенная VM с telnetd и hostfwd на 2323:

```sh
python3 tests/tcc/run.py            # 127.0.0.1:2323
python3 tests/tcc/run.py --port N
```

Раннер пушит исходники через telnet, компилирует `/bin/tcc`, сверяет вывод
и коды возврата по уведомлению job control. Exit code 0 = всё успешно.