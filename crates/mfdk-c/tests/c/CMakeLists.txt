# The C tests of libmfdk, built against an installed prefix:
#   cmake -S crates/mfdk-c/tests/c -B build -DCMAKE_PREFIX_PATH=<prefix>
cmake_minimum_required(VERSION 3.25)
project(mfdk_c_tests C)

set(CMAKE_C_STANDARD 11)
set(CMAKE_C_STANDARD_REQUIRED ON)
# The floating point flags come from the C ABI's targets alone, which the
# checks below hold to.
add_compile_options(-Wall -Wextra -Werror)
if(CMAKE_C_COMPILER_ID STREQUAL "Clang" AND CMAKE_C_COMPILER_VERSION VERSION_GREATER_EQUAL 20)
  add_compile_options(-Wfunction-effects)
endif()

set(repo "${CMAKE_CURRENT_SOURCE_DIR}/../../../..")
find_package(mfdk 0 CONFIG REQUIRED)
find_package(PkgConfig REQUIRED)
pkg_check_modules(mfdk_pc REQUIRED IMPORTED_TARGET mfdk)

# Every way to build a C function carries no FMA contraction and no fast
# math, with or without the pinned libm.
get_filename_component(prefix "${mfdk_DIR}/../../.." ABSOLUTE)
set(ENV{PKG_CONFIG_PATH} "${prefix}/lib/pkgconfig")
foreach(pair mfdk|mfdk mfdk-libm|libm mfdk-harness|harness)
  string(REPLACE "|" ";" pair "${pair}")
  list(GET pair 0 module)
  list(GET pair 1 target)
  execute_process(COMMAND ${PKG_CONFIG_EXECUTABLE} --cflags ${module}
    OUTPUT_VARIABLE cflags COMMAND_ERROR_IS_FATAL ANY)
  get_target_property(options mfdk::${target} INTERFACE_COMPILE_OPTIONS)
  foreach(flag -ffp-contract=off -fno-fast-math)
    if(NOT cflags MATCHES "${flag}" OR NOT flag IN_LIST options)
      message(FATAL_ERROR "${module} does not carry ${flag}")
    endif()
  endforeach()
endforeach()
foreach(notice libm-LICENSE.txt nmos-models-LICENSE nmos-models-NOTICE)
  if(NOT EXISTS "${prefix}/share/doc/mfdk/${notice}")
    message(FATAL_ERROR "${notice} is not installed")
  endif()
endforeach()

enable_testing()

add_library(tcgen STATIC tcgen.c)
target_link_libraries(tcgen PUBLIC mfdk::mfdk)

add_executable(describe_test describe_test.c)
target_link_libraries(describe_test tcgen)
add_test(NAME describe COMMAND describe_test "${repo}/examples/timecode/mfdk.descriptor.json")

add_executable(abi_test abi_test.c)
target_link_libraries(abi_test tcgen)
add_test(NAME abi COMMAND abi_test)

add_executable(sigpipe_test sigpipe_test.c)
target_link_libraries(sigpipe_test tcgen)
add_test(NAME sigpipe COMMAND sigpipe_test)
add_executable(ext_test ext_test.c)
target_link_libraries(ext_test mfdk::mfdk)
add_test(NAME ext COMMAND ext_test)

# The same function through the runtime, linked by pkg-config.
add_executable(run_tcgen run_tcgen.c tcgen.c)
target_link_libraries(run_tcgen PkgConfig::mfdk_pc)
add_test(NAME run_describe
  COMMAND ${CMAKE_COMMAND} -DPROG=$<TARGET_FILE:run_tcgen>
    -DWANT=${repo}/examples/timecode/mfdk.descriptor.json
    -P ${CMAKE_CURRENT_SOURCE_DIR}/run_describe.cmake)

# The harness archive alone: it holds the C ABI and the pinned libm.
add_executable(harness_test harness_test.c tcgen.c)
target_link_libraries(harness_test mfdk::harness)
add_test(NAME harness COMMAND harness_test)
add_executable(input_test input_test.c)
target_link_libraries(input_test mfdk::harness)
foreach(kind data event video audio)
  add_test(NAME harness_input_${kind} COMMAND input_test ${kind})
endforeach()

# sin and the others from the pinned libm, and the check that fails a
# binary taking them from libm.so.6.
add_executable(libm_test libm_test.c)
target_link_libraries(libm_test mfdk::libm)
mfdk_check_libm(libm_test)
add_test(NAME libm COMMAND libm_test)
add_test(NAME libm_check_pinned COMMAND ${MFDK_LIBM_CHECK} $<TARGET_FILE:libm_test>)
add_executable(libm_system libm_test.c)
target_link_libraries(libm_system m)
add_test(NAME libm_check_system COMMAND ${MFDK_LIBM_CHECK} $<TARGET_FILE:libm_system>)
set_tests_properties(libm_check_system PROPERTIES PASS_REGULAR_EXPRESSION "takes these from")
# An ldd that resolves nothing, as for a binary of another architecture.
file(WRITE ${CMAKE_CURRENT_BINARY_DIR}/no-ldd/ldd "#!/bin/sh\nexit 1\n")
file(CHMOD ${CMAKE_CURRENT_BINARY_DIR}/no-ldd/ldd FILE_PERMISSIONS OWNER_READ OWNER_EXECUTE)
add_test(NAME libm_check_unresolved COMMAND env "PATH=${CMAKE_CURRENT_BINARY_DIR}/no-ldd:$ENV{PATH}"
  ${MFDK_LIBM_CHECK} $<TARGET_FILE:libm_test>)
set_tests_properties(libm_check_unresolved PROPERTIES
  PASS_REGULAR_EXPRESSION "cannot resolve the libraries of")

# The other ways to the system's code: a vector function, glibc's static
# libm, a shared library calling libm.so.6, and a shared library holding
# the archive but exporting it, so its calls can bind elsewhere. Kept
# local, the archive passes.
add_executable(libm_vector vector.c)
target_link_libraries(libm_vector -l:libmvec.so.1)
add_executable(libm_static libm_test.c)
target_link_libraries(libm_static m)
target_link_options(libm_static PRIVATE -static)
add_library(compute_system SHARED compute.c)
target_link_libraries(compute_system m)
add_library(compute_exported SHARED compute.c)
target_link_libraries(compute_exported mfdk::libm)
add_library(compute_local SHARED compute.c)
target_link_libraries(compute_local mfdk::libm)
target_link_options(compute_local PRIVATE -Wl,--exclude-libs,libmfdk_libm.a)
foreach(lib compute_system compute_exported compute_local)
  add_executable(${lib}_main compute_main.c)
  target_link_libraries(${lib}_main ${lib})
endforeach()
foreach(case IN ITEMS
    "libm_vector|takes vector functions"
    "libm_static|defines these, not from the archive"
    "compute_system_main|libcompute_system.so takes these from"
    "compute_exported_main|libcompute_exported.so exports these of the archive")
  string(REPLACE "|" ";" case "${case}")
  list(GET case 0 target)
  list(GET case 1 reason)
  add_test(NAME libm_check_${target} COMMAND ${MFDK_LIBM_CHECK} $<TARGET_FILE:${target}>)
  set_tests_properties(libm_check_${target} PROPERTIES PASS_REGULAR_EXPRESSION "${reason}")
endforeach()
add_test(NAME libm_check_local COMMAND ${MFDK_LIBM_CHECK} $<TARGET_FILE:compute_local_main>)

# mfdk.h refuses fast math.
get_target_property(fast_include mfdk::mfdk INTERFACE_INCLUDE_DIRECTORIES)
add_test(NAME fast_math
  COMMAND ${CMAKE_C_COMPILER} -fsyntax-only -ffast-math -I${fast_include}
    ${CMAKE_CURRENT_SOURCE_DIR}/fast_math.c)
set_tests_properties(fast_math PROPERTIES
  PASS_REGULAR_EXPRESSION "a function is not built with fast math")

# The generator on the hard-rt path, in golden mode: its rows are the
# Rust function's. Golden mode needs a release libmfdk and libmxl.
add_executable(run_tcgen_hard_rt run_tcgen.c tcgen.c)
target_compile_definitions(run_tcgen_hard_rt PRIVATE TCGEN_HARD_RT)
target_link_libraries(run_tcgen_hard_rt mfdk::mfdk mfdk::libm)
mfdk_check_libm(run_tcgen_hard_rt)
option(MFDK_C_GOLDEN "Run the golden scenarios" OFF)
if(MFDK_C_GOLDEN)
  if(NOT EXISTS /opt/mxl/lib/libmxl.so.1)
    message(FATAL_ERROR "golden mode loads /opt/mxl/lib/libmxl.so.1, which is missing")
  endif()
  file(GLOB scenarios ${repo}/examples/timecode/tests/golden/*.json)
  list(FILTER scenarios EXCLUDE REGEX "\\.rows\\.json$")
  foreach(scenario IN LISTS scenarios)
    get_filename_component(name ${scenario} NAME_WE)
    add_test(NAME golden_${name}
      COMMAND ${CMAKE_COMMAND} -DPROG=$<TARGET_FILE:run_tcgen_hard_rt> -DSCENARIO=${scenario}
        -DROWS=${repo}/examples/timecode/tests/golden/${name}.rows.json
        -DOUT=${CMAKE_CURRENT_BINARY_DIR}/${name}.rows.json
        -P ${CMAKE_CURRENT_SOURCE_DIR}/golden.cmake)
  endforeach()
endif()

# clang 20 and later check MFDK_NONBLOCKING: a process that allocates
# does not compile, a process_pull that waits does.
if(CMAKE_C_COMPILER_ID STREQUAL "Clang" AND CMAKE_C_COMPILER_VERSION VERSION_GREATER_EQUAL 20)
  get_target_property(mfdk_include mfdk::mfdk INTERFACE_INCLUDE_DIRECTORIES)
  add_test(NAME nonblocking
    COMMAND ${CMAKE_C_COMPILER} -fsyntax-only -Werror -Wfunction-effects -I${mfdk_include}
      ${CMAKE_CURRENT_SOURCE_DIR}/blocking_process.c)
  # The compile fails, and for the call process makes, not for any other
  # error: CTest takes this diagnostic in place of the exit code.
  set_tests_properties(nonblocking PROPERTIES
    PASS_REGULAR_EXPRESSION "must not call non-'nonblocking' function 'malloc'")
  # process_pull carries no MFDK_NONBLOCKING: one that waits compiles.
  add_test(NAME pull_process_waits
    COMMAND ${CMAKE_C_COMPILER} -fsyntax-only -Werror -Wfunction-effects -I${mfdk_include}
      ${CMAKE_CURRENT_SOURCE_DIR}/pull_waits.c)
endif()
