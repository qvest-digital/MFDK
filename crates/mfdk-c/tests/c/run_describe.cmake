# Runs PROG --mfdk-describe and compares what it prints with WANT.
execute_process(COMMAND ${PROG} --mfdk-describe OUTPUT_VARIABLE got RESULT_VARIABLE rc)
if(NOT rc EQUAL 0)
  message(FATAL_ERROR "exit ${rc}")
endif()
file(READ ${WANT} want)
if(NOT got STREQUAL want)
  message(FATAL_ERROR "the descriptor differs:\n${got}")
endif()
